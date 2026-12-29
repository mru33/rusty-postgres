//! End-to-end tests for catalog function counterparts, validators and WAL
//! summary helpers.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};
use rusty_wal::{DEFAULT_SEGMENT_SIZE, Lsn, SegmentNaming, TimelineId, WalSummarizer};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_server_catalog_extras2_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let mut options = Options::with_pgdata(&directory);
        options.username = Some("postgres".to_owned());
        options.auth_local = AuthMethod::Trust;
        options.auth_host = AuthMethod::Trust;
        options.no_locale = true;
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        initialize(&options, &mut input, &mut out, &mut err).expect("initdb creates the cluster");
        Self { directory }
    }

    fn path(&self) -> &Path {
        &self.directory
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn start_server(cluster: &Cluster) -> ServerHandle {
    let mut config = Config::new();
    config.set("port", "0").expect("ephemeral port");
    config
        .set("listen_addresses", "127.0.0.1")
        .expect("loopback");
    config
        .set("unix_socket_directories", "")
        .expect("no unix socket");
    config
        .set(
            "data_directory",
            cluster.path().to_str().expect("utf-8 path"),
        )
        .expect("data directory");
    config.set("log_statement", "none").expect("quiet logs");
    Server::start(config).expect("server starts")
}

fn connect(handle: &ServerHandle) -> Client {
    let port = handle.local_addr().expect("TCP listener").port();
    let options = ClientOptions::new("postgres")
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    Client::connect(options).expect("client connects")
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    if results.is_empty() || results[0].rows.is_empty() {
        return None;
    }
    text(&results[0], 0, 0)
}

fn column(client: &mut Client, sql: &str) -> Vec<String> {
    let results = run(client, sql);
    if results.is_empty() {
        return Vec::new();
    }
    (0..results[0].rows.len())
        .map(|row| text(&results[0], row, 0).unwrap_or_default())
        .collect()
}

fn row_texts(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = run(client, sql);
    if results.is_empty() {
        return Vec::new();
    }
    (0..results[0].rows.len())
        .map(|row| {
            (0..results[0].rows[row].len())
                .map(|col| text(&results[0], row, col).unwrap_or_default())
                .collect()
        })
        .collect()
}

fn composite(value: &str) -> Vec<String> {
    rusty_types::composite::parse(value)
        .expect("valid composite text")
        .into_iter()
        .map(|field| field.unwrap_or_default())
        .collect()
}

fn composite_rows(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    column(client, sql).iter().map(|row| composite(row)).collect()
}

fn query_error(client: &mut Client, sql: &str) -> (String, String) {
    let error = client.simple_query(sql).expect_err("query must fail");
    (
        error.sqlstate().unwrap_or("").to_owned(),
        error.to_string(),
    )
}

#[test]
fn view_counterpart_functions_match_views() {
    let cluster = Cluster::new();
    let ident_path = cluster.path().join("pg_ident.conf");
    let mut ident = std::fs::read_to_string(&ident_path).expect("read pg_ident.conf");
    ident.push_str("\nmap1  system_user  db_user\n");
    std::fs::write(&ident_path, ident).expect("write pg_ident.conf");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let view = row_texts(
        &mut client,
        "SELECT name, default_version, comment FROM pg_available_extensions ORDER BY name",
    );
    let function = composite_rows(&mut client, "SELECT * FROM pg_available_extensions()");
    assert_eq!(function, view);
    assert!(!function.is_empty());
    assert!(function[0][0].contains("plpgsql"), "{function:?}");

    let view = row_texts(
        &mut client,
        "SELECT line_number, type, \"database\", user_name, address, netmask, auth_method, options, error \
         FROM pg_hba_file_rules ORDER BY line_number",
    );
    let function = composite_rows(&mut client, "SELECT * FROM pg_hba_file_rules()");
    assert_eq!(function, view);
    assert_eq!(function.len(), 3, "{function:?}");
    assert_eq!(function[0][1], "local");
    assert_eq!(function[0][2], "{all}");
    assert_eq!(function[0][6], "trust");

    let view = row_texts(
        &mut client,
        "SELECT line_number, map_name, sys_name, pg_username, error \
         FROM pg_ident_file_mappings ORDER BY line_number",
    );
    let function = composite_rows(&mut client, "SELECT * FROM pg_ident_file_mappings()");
    assert_eq!(function, view);
    assert_eq!(function.len(), 1, "{function:?}");
    assert_eq!(function[0][1], "map1");
    assert_eq!(function[0][2], "system_user");
    assert_eq!(function[0][3], "db_user");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn tablespace_databases_reports_catalog_usage() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let databases = column(&mut client, "SELECT oid::text FROM pg_database ORDER BY oid");
    assert_eq!(
        column(&mut client, "SELECT * FROM pg_tablespace_databases(1663)"),
        databases
    );
    assert!(column(&mut client, "SELECT * FROM pg_tablespace_databases(1664)").is_empty());
    assert!(column(&mut client, "SELECT * FROM pg_tablespace_databases(999999)").is_empty());

    let ts_dir = std::env::temp_dir().join(format!(
        "rusty_catalog_extras2_ts_{}_{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&ts_dir).expect("tablespace directory");
    run(
        &mut client,
        &format!("CREATE TABLESPACE ts2 LOCATION '{}'", ts_dir.display()),
    );
    let ts_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_tablespace WHERE spcname = 'ts2'",
    )
    .expect("tablespace oid");
    assert!(
        column(
            &mut client,
            &format!("SELECT * FROM pg_tablespace_databases({ts_oid})")
        )
        .is_empty()
    );

    run(&mut client, "CREATE TABLE ts_table (id int) TABLESPACE ts2");
    let postgres_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_database WHERE datname = 'postgres'",
    )
    .expect("postgres database oid");
    assert_eq!(
        column(
            &mut client,
            &format!("SELECT * FROM pg_tablespace_databases({ts_oid})")
        ),
        vec![postgres_oid.clone()]
    );

    run(&mut client, "CREATE TABLE ts_table2 (id int)");
    run(&mut client, "ALTER TABLE ts_table2 SET TABLESPACE ts2");
    assert_eq!(
        column(
            &mut client,
            &format!("SELECT * FROM pg_tablespace_databases({ts_oid})")
        ),
        vec![postgres_oid]
    );

    run(&mut client, "DROP TABLE ts_table");
    run(&mut client, "DROP TABLE ts_table2");
    run(&mut client, "DROP TABLESPACE ts2");
    let _ = std::fs::remove_dir_all(&ts_dir);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_nextoid_validates_and_advances_allocator() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let first = scalar(
        &mut client,
        "SELECT pg_nextoid('pg_class'::regclass, 'oid', 'pg_class_oid_index'::regclass)",
    )
    .expect("first oid")
    .parse::<u32>()
    .expect("numeric oid");
    let second = scalar(
        &mut client,
        "SELECT pg_nextoid('pg_class'::regclass, 'oid', 'pg_class_oid_index'::regclass)",
    )
    .expect("second oid")
    .parse::<u32>()
    .expect("numeric oid");
    let third = scalar(
        &mut client,
        "SELECT pg_nextoid('pg_class', 'oid', 'pg_class_oid_index')",
    )
    .expect("third oid")
    .parse::<u32>()
    .expect("numeric oid");
    assert!(first >= 16_384, "first oid: {first}");
    assert_eq!(second, first + 1);
    assert_eq!(third, second + 1);

    run(&mut client, "CREATE TABLE user_table (a int)");
    let table_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname = 'user_table'",
    )
    .expect("user table oid");

    let (state, message) = query_error(
        &mut client,
        &format!(
            "SELECT pg_nextoid({table_oid}::oid, 'a', 'pg_class_oid_index'::regclass)"
        ),
    );
    assert_eq!(state, "22023");
    assert!(message.contains("can only be used on system catalogs"), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT pg_nextoid('pg_class'::regclass, 'no_such_column', 'pg_class_oid_index'::regclass)",
    );
    assert_eq!(state, "42703");
    assert!(
        message.contains("column \"no_such_column\" of relation \"pg_class\" does not exist"),
        "{message}"
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT pg_nextoid('pg_class'::regclass, 'relname', 'pg_class_oid_index'::regclass)",
    );
    assert_eq!(state, "22023");
    assert!(message.contains("column \"relname\" is not of type oid"), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT pg_nextoid('pg_class'::regclass, 'oid', 'pg_type_oid_index'::regclass)",
    );
    assert_eq!(state, "22023");
    assert!(
        message.contains("index \"pg_type_oid_index\" does not belong to table \"pg_class\""),
        "{message}"
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT pg_nextoid(999999::oid, 'oid', 'pg_class_oid_index'::regclass)",
    );
    assert_eq!(state, "42P01");
    assert!(message.contains("could not open relation with OID 999999"), "{message}");

    run(&mut client, "SET default_transaction_read_only = on");
    let (state, _) = query_error(
        &mut client,
        "SELECT pg_nextoid('pg_class'::regclass, 'oid', 'pg_class_oid_index'::regclass)",
    );
    assert_eq!(state, "25006");
    run(&mut client, "RESET default_transaction_read_only");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn satisfies_hash_partition_matches_routing() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE hashed (a int) PARTITION BY HASH (a)",
    );
    for remainder in 0..4 {
        run(
            &mut client,
            &format!(
                "CREATE TABLE hashed_{remainder} PARTITION OF hashed FOR VALUES WITH (MODULUS 4, REMAINDER {remainder})"
            ),
        );
    }
    let parent_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname = 'hashed'",
    )
    .expect("parent oid");

    let expected = [
        (1, 0),
        (2, 2),
        (3, 1),
        (4, 3),
        (5, 1),
        (6, 3),
        (7, 3),
        (8, 1),
    ];
    for (value, bucket) in expected {
        assert_eq!(
            scalar(
                &mut client,
                &format!(
                    "SELECT satisfies_hash_partition({parent_oid}::oid, 4, {bucket}, {value})"
                )
            )
            .as_deref(),
            Some("t"),
            "value {value} bucket {bucket}"
        );
        let other = (bucket + 1) % 4;
        assert_eq!(
            scalar(
                &mut client,
                &format!(
                    "SELECT satisfies_hash_partition({parent_oid}::oid, 4, {other}, {value})"
                )
            )
            .as_deref(),
            Some("f"),
            "value {value} other bucket {other}"
        );
    }
    assert_eq!(
        scalar(
            &mut client,
            "SELECT satisfies_hash_partition('hashed'::regclass, 4, 0, 1)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT satisfies_hash_partition('hashed'::regclass, 4, 0, VARIADIC ARRAY[1])"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT satisfies_hash_partition(NULL::oid, 4, 0, 1)"
        )
        .as_deref(),
        Some("f")
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT satisfies_hash_partition('hashed'::regclass, 0, 0, 1)",
    );
    assert_eq!(state, "22023");
    assert!(
        message.contains("modulus for hash partition must be an integer value greater than zero"),
        "{message}"
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT satisfies_hash_partition('hashed'::regclass, 4, -1, 1)",
    );
    assert_eq!(state, "22023");
    assert!(
        message.contains(
            "remainder for hash partition must be an integer value greater than or equal to zero"
        ),
        "{message}"
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT satisfies_hash_partition('hashed'::regclass, 4, 4, 1)",
    );
    assert_eq!(state, "22023");
    assert!(
        message.contains("remainder for hash partition must be less than modulus"),
        "{message}"
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT satisfies_hash_partition('hashed'::regclass, 4, 0, 1, 2)",
    );
    assert_eq!(state, "22023");
    assert!(
        message.contains(
            "number of partitioning columns (1) does not match number of partition keys provided (2)"
        ),
        "{message}"
    );

    run(&mut client, "CREATE TABLE not_hashed (a int)");
    let plain_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname = 'not_hashed'",
    )
    .expect("plain table oid");
    let (state, message) = query_error(
        &mut client,
        &format!("SELECT satisfies_hash_partition({plain_oid}::oid, 4, 0, 1)"),
    );
    assert_eq!(state, "22023");
    assert!(message.contains("\"not_hashed\" is not a hash partitioned table"), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT satisfies_hash_partition(999999::oid, 4, 0, 1)",
    );
    assert_eq!(state, "42P01");
    assert!(message.contains("could not open relation with OID 999999"), "{message}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn fdw_validator_checks_options_by_context() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT postgresql_fdw_validator(ARRAY['host=localhost', 'dbname=postgres', 'port=5432'], 1417)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT postgresql_fdw_validator(ARRAY['user=alice', 'password=secret'], 1418)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT postgresql_fdw_validator(ARRAY['use_remote_estimate=true', 'fetch_size=100'], 1417)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT postgresql_fdw_validator(ARRAY['schema_name=public', 'table_name=t'], 3113)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT postgresql_fdw_validator(ARRAY[]::text[], 1417)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT postgresql_fdw_validator(ARRAY['host=localhost'], 'pg_foreign_server'::regclass)"
        )
        .as_deref(),
        Some("t")
    );

    let (state, message) = query_error(
        &mut client,
        "SELECT postgresql_fdw_validator(ARRAY['user=alice'], 1417)",
    );
    assert_eq!(state, "42704");
    assert!(message.contains("invalid option \"user\""), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT postgresql_fdw_validator(ARRAY['host=localhost'], 2328)",
    );
    assert_eq!(state, "42704");
    assert!(message.contains("invalid option \"host\""), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT postgresql_fdw_validator(ARRAY['host=localhost'], 3113)",
    );
    assert_eq!(state, "42704");
    assert!(message.contains("invalid option \"host\""), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT postgresql_fdw_validator(ARRAY['not_an_option=x'], 1417)",
    );
    assert_eq!(state, "42704");
    assert!(message.contains("invalid option \"not_an_option\""), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT postgresql_fdw_validator(ARRAY['port=notaport'], 1417)",
    );
    assert_eq!(state, "22023");
    assert!(message.contains("invalid value for option \"port\""), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT postgresql_fdw_validator(ARRAY['sslmode=bogus'], 1417)",
    );
    assert_eq!(state, "22023");
    assert!(message.contains("invalid value for option \"sslmode\""), "{message}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn function_language_validators() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION sql_ok() RETURNS int LANGUAGE sql AS 'SELECT 1'",
    );
    run(
        &mut client,
        "CREATE FUNCTION sql_bad() RETURNS int LANGUAGE sql AS 'SELECT FROM'",
    );
    run(
        &mut client,
        "CREATE FUNCTION int_ok() RETURNS int LANGUAGE internal AS 'pg_backend_pid'",
    );
    run(
        &mut client,
        "CREATE FUNCTION int_bad() RETURNS int LANGUAGE internal AS 'not_a_builtin'",
    );
    run(
        &mut client,
        "CREATE FUNCTION c_fn() RETURNS int LANGUAGE c AS 'libexample'",
    );
    run(
        &mut client,
        "CREATE FUNCTION pl_fn() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$",
    );

    let function_oid = |client: &mut Client, name: &str| {
        scalar(
            client,
            &format!("SELECT oid::text FROM pg_proc WHERE proname = '{name}'"),
        )
        .unwrap_or_else(|| panic!("function {name} has an OID"))
    };

    let ok_oid = function_oid(&mut client, "sql_ok");
    assert_eq!(
        run(&mut client, &format!("SELECT fmgr_sql_validator({ok_oid}::oid)"))[0]
            .rows
            .len(),
        1
    );

    let bad_oid = function_oid(&mut client, "sql_bad");
    let (state, message) = query_error(
        &mut client,
        &format!("SELECT fmgr_sql_validator({bad_oid}::oid)"),
    );
    assert_eq!(state, "42601");
    assert!(message.contains("syntax error"), "{message}");

    let ok_oid = function_oid(&mut client, "int_ok");
    assert_eq!(
        run(
            &mut client,
            &format!("SELECT fmgr_internal_validator({ok_oid}::oid)")
        )[0]
            .rows
            .len(),
        1
    );

    let bad_oid = function_oid(&mut client, "int_bad");
    let (state, message) = query_error(
        &mut client,
        &format!("SELECT fmgr_internal_validator({bad_oid}::oid)"),
    );
    assert_eq!(state, "42704");
    assert!(
        message.contains("there is no built-in function named \"not_a_builtin\""),
        "{message}"
    );

    let builtin_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_proc WHERE proname = 'pg_backend_pid' LIMIT 1",
    )
    .expect("builtin function oid");
    assert_eq!(
        run(
            &mut client,
            &format!("SELECT fmgr_internal_validator({builtin_oid}::oid)")
        )[0]
            .rows
            .len(),
        1
    );

    let c_oid = function_oid(&mut client, "c_fn");
    let (state, message) = query_error(
        &mut client,
        &format!("SELECT fmgr_c_validator({c_oid}::oid)"),
    );
    assert_eq!(state, "0A000");
    assert!(message.contains("C functions are not supported"), "{message}");

    let pl_oid = function_oid(&mut client, "pl_fn");
    let (state, message) = query_error(
        &mut client,
        &format!("SELECT fmgr_sql_validator({pl_oid}::oid)"),
    );
    assert_eq!(state, "42501");
    assert!(message.contains("language \"plpgsql\""), "{message}");

    let (state, message) = query_error(
        &mut client,
        "SELECT fmgr_sql_validator(999999::oid)",
    );
    assert_eq!(state, "42883");
    assert!(
        message.contains("function with OID 999999 does not exist"),
        "{message}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn amvalidate_checks_known_access_methods() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for method in ["btree", "hash", "gin", "brin"] {
        let oid = scalar(
            &mut client,
            &format!("SELECT oid::text FROM pg_am WHERE amname = '{method}'"),
        )
        .unwrap_or_else(|| panic!("access method {method}"));
        assert_eq!(
            scalar(&mut client, &format!("SELECT amvalidate({oid}::oid)")).as_deref(),
            Some("t"),
            "access method {method}"
        );
    }
    let heap = scalar(
        &mut client,
        "SELECT oid::text FROM pg_am WHERE amname = 'heap'",
    )
    .expect("heap access method");
    assert_eq!(
        scalar(&mut client, &format!("SELECT amvalidate({heap}::oid)")).as_deref(),
        Some("f")
    );

    let (state, message) = query_error(&mut client, "SELECT amvalidate(999999::oid)");
    assert_eq!(state, "42704");
    assert!(
        message.contains("access method with OID 999999 does not exist"),
        "{message}"
    );

    assert_eq!(
        scalar(&mut client, "SELECT amvalidate(9300::oid)").as_deref(),
        Some("t")
    );

    run(&mut client, "CREATE TABLE am_table (a int)");
    run(&mut client, "CREATE INDEX am_index ON am_table USING brin (a)");
    let index_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname = 'am_index'",
    )
    .expect("index oid");
    assert_eq!(
        scalar(&mut client, &format!("SELECT amvalidate({index_oid}::oid)")).as_deref(),
        Some("t")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn wal_summary_functions_report_persisted_summaries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert!(
        column(&mut client, "SELECT * FROM pg_available_wal_summaries()").is_empty()
    );
    let state = composite_rows(&mut client, "SELECT * FROM pg_get_wal_summarizer_state()");
    assert_eq!(state.len(), 1);
    assert_eq!(state[0], vec!["0", "0/0", "0/0", ""]);

    let summary_dir = cluster.path().join("pg_wal").join("summaries");
    let naming = SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE)
        .expect("default segment naming");
    let mut summarizer = WalSummarizer::new(&summary_dir, naming);
    summarizer.observe_block(Lsn::new(0x0010_0000), 42, 5);
    summarizer.observe_block(Lsn::new(0x0010_2000), 42, 6);
    summarizer.observe_block(Lsn::new(0x0100_0000), 43, 1);
    summarizer.observe_block(Lsn::new(0x0100_1000), 44, 2);
    assert_eq!(summarizer.persist().expect("persist summaries"), 2);

    let available = composite_rows(&mut client, "SELECT * FROM pg_available_wal_summaries()");
    assert_eq!(available.len(), 2, "{available:?}");
    assert_eq!(available[0], vec!["0/100000", "0/102000", "1"]);
    assert_eq!(available[1], vec!["0/1000000", "0/1001000", "1"]);

    let first = composite_rows(
        &mut client,
        "SELECT * FROM pg_wal_summary_contents('0/100000'::pg_lsn, '0/102000'::pg_lsn, 1::oid)",
    );
    assert_eq!(
        first,
        vec![
            vec!["42", "0", "0", "5", "f"],
            vec!["42", "0", "0", "6", "f"],
        ]
    );

    let second = composite_rows(
        &mut client,
        "SELECT * FROM pg_wal_summary_contents('0/1000000'::pg_lsn, '0/1001000'::pg_lsn, 1::oid)",
    );
    assert_eq!(
        second,
        vec![
            vec!["43", "0", "0", "1", "f"],
            vec!["44", "0", "0", "2", "f"],
        ]
    );

    let state = composite_rows(&mut client, "SELECT * FROM pg_get_wal_summarizer_state()");
    assert_eq!(state.len(), 1);
    let current_wal = scalar(&mut client, "SELECT pg_current_wal_lsn()::text")
        .expect("current WAL LSN");
    assert_eq!(state[0][0], "1");
    assert_eq!(state[0][1], "0/1001000");
    assert_eq!(state[0][2], current_wal);
    assert_eq!(state[0][3], "");

    let (state_code, message) = query_error(
        &mut client,
        "SELECT * FROM pg_wal_summary_contents('0/100000'::pg_lsn, '0/102000'::pg_lsn, 0::oid)",
    );
    assert_eq!(state_code, "22023");
    assert!(message.contains("invalid timeline 0"), "{message}");

    let (state_code, message) = query_error(
        &mut client,
        "SELECT * FROM pg_wal_summary_contents('0/1'::pg_lsn, '0/2'::pg_lsn, 1::oid)",
    );
    assert_eq!(state_code, "58P01");
    assert!(message.contains("could not open file"), "{message}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
