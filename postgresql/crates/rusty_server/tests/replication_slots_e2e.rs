//! End-to-end tests for replication slot functions and views.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_server_replication_slots_{}_{}",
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

fn row_texts(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .map(|row| {
            (0..results[0].rows[row].len())
                .map(|column| text(&results[0], row, column).unwrap_or_default())
                .collect()
        })
        .collect()
}

fn parse_lsn(value: &str) -> u64 {
    let (high, low) = value.split_once('/').expect("lsn has two halves");
    (u64::from_str_radix(high, 16).expect("hex high") << 32)
        | u64::from_str_radix(low, 16).expect("hex low")
}

fn format_lsn(value: u64) -> String {
    format!("{:X}/{:X}", value >> 32, value & 0xffff_ffff)
}

/// Extracts the LSN field from a composite `(slot_name,lsn)` result.
fn composite_lsn(composite: &str) -> Option<String> {
    let inner = composite
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
        .unwrap_or(composite);
    let (_, lsn) = inner.split_once(',').unwrap_or((inner, ""));
    if lsn.is_empty() {
        None
    } else {
        Some(lsn.to_owned())
    }
}

fn create_physical(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    composite_lsn(&text(&results[0], 0, 0).expect("composite row"))
}

fn wait_for_count(client: &mut Client, sql: &str, expected: &str) {
    for _ in 0..100 {
        if scalar(client, sql).as_deref() == Some(expected) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(scalar(client, sql).as_deref(), Some(expected), "{sql}");
}

#[test]
fn physical_slot_lifecycle_and_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Default immediately_reserve is false: the returned LSN and view values are NULL.
    let unreserved = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('slot_unreserved')",
    );
    assert_eq!(unreserved, None);
    let rows = row_texts(
        &mut client,
        "SELECT slot_name, plugin, slot_type, datoid, database, temporary, active, active_pid, restart_lsn, confirmed_flush_lsn, two_phase FROM pg_replication_slots WHERE slot_name = 'slot_unreserved'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "slot_unreserved");
    assert_eq!(rows[0][1], "");
    assert_eq!(rows[0][2], "physical");
    assert_eq!(rows[0][3], "");
    assert_eq!(rows[0][4], "");
    assert_eq!(rows[0][5], "f");
    assert_eq!(rows[0][6], "f");
    assert_eq!(rows[0][7], "");
    assert_eq!(rows[0][8], "");
    assert_eq!(rows[0][9], "");
    assert_eq!(rows[0][10], "f");

    // Reserve WAL immediately.
    let reserved = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('slot_reserved', true)",
    )
    .expect("reserved slot has an LSN");
    assert!(parse_lsn(&reserved) > 0, "reserved lsn: {reserved}");
    let rows = row_texts(
        &mut client,
        "SELECT slot_name, slot_type, database, active, restart_lsn, confirmed_flush_lsn FROM pg_replication_slots WHERE slot_name = 'slot_reserved'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "slot_reserved");
    assert_eq!(rows[0][1], "physical");
    assert_eq!(rows[0][2], "");
    assert_eq!(rows[0][3], "f");
    assert_eq!(rows[0][4], reserved);
    assert_eq!(rows[0][5], "");

    // pg_get_replication_slots() exposes the same rows as composite text.
    let composite_rows = row_texts(&mut client, "SELECT * FROM pg_get_replication_slots()");
    assert!(
        composite_rows
            .iter()
            .any(|row| row[0].contains("slot_reserved") && row[0].contains(&reserved)),
        "composite rows: {composite_rows:?}"
    );

    // Duplicate creation fails with 42710.
    let error = client
        .simple_query("SELECT * FROM pg_create_physical_replication_slot('slot_reserved')")
        .expect_err("duplicate slot");
    assert_eq!(error.sqlstate(), Some("42710"));
    assert!(error.to_string().contains("already exists"), "{error}");

    // Invalid names fail with 42602.
    for invalid in ["Upper", "with-dash", "with space", ""] {
        let error = client
            .simple_query(&format!(
                "SELECT * FROM pg_create_physical_replication_slot('{invalid}')"
            ))
            .expect_err("invalid slot name");
        assert_eq!(error.sqlstate(), Some("42602"), "{invalid:?}: {error}");
    }
    let long_name = "x".repeat(64);
    let error = client
        .simple_query(&format!(
            "SELECT * FROM pg_create_physical_replication_slot('{long_name}')"
        ))
        .expect_err("long slot name");
    assert_eq!(error.sqlstate(), Some("42602"));

    // Drop removes a slot; dropping it again fails with 42704.
    run(
        &mut client,
        "SELECT pg_drop_replication_slot('slot_reserved')",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'slot_reserved'"
        )
        .as_deref(),
        Some("0")
    );
    let error = client
        .simple_query("SELECT pg_drop_replication_slot('slot_reserved')")
        .expect_err("missing slot");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("does not exist"), "{error}");

    run(
        &mut client,
        "SELECT pg_drop_replication_slot('slot_unreserved')",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn logical_slots_copy_and_advance() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let lsn = create_physical(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('logical_src', 'pgoutput')",
    )
    .expect("logical slot lsn");
    let rows = row_texts(
        &mut client,
        "SELECT slot_name, plugin, slot_type, database, temporary, active, restart_lsn, confirmed_flush_lsn, two_phase FROM pg_replication_slots WHERE slot_name = 'logical_src'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "logical_src");
    assert_eq!(rows[0][1], "pgoutput");
    assert_eq!(rows[0][2], "logical");
    assert_eq!(rows[0][3], "postgres");
    assert_eq!(rows[0][4], "f");
    assert_eq!(rows[0][5], "f");
    assert_eq!(rows[0][6], lsn);
    assert_eq!(rows[0][7], lsn);
    assert_eq!(rows[0][8], "f");

    // Two-phase decoding flag is stored.
    let lsn_two = create_physical(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('logical_two', 'test_decoding', false, true)",
    )
    .expect("two-phase slot lsn");
    assert!(parse_lsn(&lsn_two) >= parse_lsn(&lsn));
    assert_eq!(
        scalar(
            &mut client,
            "SELECT two_phase FROM pg_replication_slots WHERE slot_name = 'logical_two'"
        )
        .as_deref(),
        Some("t")
    );

    // Duplicate logical slot.
    let error = client
        .simple_query("SELECT * FROM pg_create_logical_replication_slot('logical_src', 'pgoutput')")
        .expect_err("duplicate logical slot");
    assert_eq!(error.sqlstate(), Some("42710"));

    // Empty plugin name is rejected.
    let error = client
        .simple_query("SELECT * FROM pg_create_logical_replication_slot('bad_plugin', '')")
        .expect_err("empty plugin");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(error.to_string().contains("plugin"), "{error}");

    // Copy logical slot without changing the plugin.
    let copied = create_physical(
        &mut client,
        "SELECT * FROM pg_copy_logical_replication_slot('logical_src', 'logical_copy')",
    )
    .expect("copied logical slot lsn");
    assert_eq!(copied, lsn);
    let rows = row_texts(
        &mut client,
        "SELECT plugin, slot_type, database, restart_lsn, confirmed_flush_lsn FROM pg_replication_slots WHERE slot_name = 'logical_copy'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "pgoutput");
    assert_eq!(rows[0][1], "logical");
    assert_eq!(rows[0][2], "postgres");
    assert_eq!(rows[0][3], lsn);
    assert_eq!(rows[0][4], lsn);

    // Copy logical slot overriding the plugin.
    let overridden = create_physical(
        &mut client,
        "SELECT * FROM pg_copy_logical_replication_slot('logical_src', 'logical_override', false, 'wal2json')",
    )
    .expect("copied logical slot with plugin override");
    assert_eq!(overridden, lsn);
    assert_eq!(
        scalar(
            &mut client,
            "SELECT plugin FROM pg_replication_slots WHERE slot_name = 'logical_override'"
        )
        .as_deref(),
        Some("wal2json")
    );

    // Copy errors: missing source, existing destination, self copy, wrong kind.
    let error = client
        .simple_query("SELECT * FROM pg_copy_logical_replication_slot('no_such_slot', 'new_slot')")
        .expect_err("missing copy source");
    assert_eq!(error.sqlstate(), Some("42704"));
    let error = client
        .simple_query(
            "SELECT * FROM pg_copy_logical_replication_slot('logical_src', 'logical_copy')",
        )
        .expect_err("existing copy destination");
    assert_eq!(error.sqlstate(), Some("42710"));
    let error = client
        .simple_query(
            "SELECT * FROM pg_copy_logical_replication_slot('logical_src', 'logical_src')",
        )
        .expect_err("self copy");
    assert_eq!(error.sqlstate(), Some("22023"));
    let error = client
        .simple_query(
            "SELECT * FROM pg_copy_physical_replication_slot('logical_src', 'wrong_kind')",
        )
        .expect_err("logical copied as physical");
    assert_eq!(error.sqlstate(), Some("0A000"));
    let error = client
        .simple_query("SELECT * FROM pg_copy_logical_replication_slot('logical_src', 'BadName')")
        .expect_err("invalid destination name");
    assert_eq!(error.sqlstate(), Some("42602"));

    // Physical copy.
    let phys_lsn = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('phys_src', true)",
    )
    .expect("physical source lsn");
    let phys_copy = create_physical(
        &mut client,
        "SELECT * FROM pg_copy_physical_replication_slot('phys_src', 'phys_copy')",
    )
    .expect("physical copy lsn");
    assert_eq!(phys_copy, phys_lsn);
    let rows = row_texts(
        &mut client,
        "SELECT slot_type, plugin, database, restart_lsn FROM pg_replication_slots WHERE slot_name = 'phys_copy'",
    );
    assert_eq!(rows[0][0], "physical");
    assert_eq!(rows[0][1], "");
    assert_eq!(rows[0][2], "");
    assert_eq!(rows[0][3], phys_lsn);
    let error = client
        .simple_query("SELECT * FROM pg_copy_logical_replication_slot('phys_src', 'wrong_kind2')")
        .expect_err("physical copied as logical");
    assert_eq!(error.sqlstate(), Some("0A000"));

    // Slot advance on a logical slot.
    let target_value = parse_lsn(&lsn) + 0x1000;
    let target = format_lsn(target_value);
    let results = run(
        &mut client,
        &format!("SELECT * FROM pg_replication_slot_advance('logical_src', '{target}'::pg_lsn)"),
    );
    let advanced = text(&results[0], 0, 0).expect("advance composite");
    assert_eq!(composite_lsn(&advanced).as_deref(), Some(target.as_str()));
    let rows = row_texts(
        &mut client,
        "SELECT restart_lsn, confirmed_flush_lsn FROM pg_replication_slots WHERE slot_name = 'logical_src'",
    );
    assert_eq!(rows[0][0], target);
    assert_eq!(rows[0][1], target);

    // Advancing backwards is rejected with 55000.
    let error = client
        .simple_query(&format!(
            "SELECT * FROM pg_replication_slot_advance('logical_src', '{lsn}'::pg_lsn)"
        ))
        .expect_err("backward advance");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(error.to_string().contains("minimum is"), "{error}");

    // Invalid and missing targets.
    let error = client
        .simple_query("SELECT * FROM pg_replication_slot_advance('logical_src', '0/0'::pg_lsn)")
        .expect_err("invalid target");
    assert_eq!(error.sqlstate(), Some("22023"));
    let error = client
        .simple_query(&format!(
            "SELECT * FROM pg_replication_slot_advance('missing_slot', '{target}'::pg_lsn)"
        ))
        .expect_err("missing advance slot");
    assert_eq!(error.sqlstate(), Some("42704"));

    // Advancing an unreserved physical slot is rejected like PostgreSQL.
    let _ = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('unreserved_for_advance')",
    );
    let error = client
        .simple_query(&format!(
            "SELECT * FROM pg_replication_slot_advance('unreserved_for_advance', '{target}'::pg_lsn)"
        ))
        .expect_err("unreserved advance");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(error.to_string().contains("cannot be advanced"), "{error}");

    for slot in [
        "logical_src",
        "logical_two",
        "logical_copy",
        "logical_override",
        "phys_src",
        "phys_copy",
        "unreserved_for_advance",
    ] {
        run(
            &mut client,
            &format!("SELECT pg_drop_replication_slot('{slot}')"),
        );
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn slots_persist_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let phys_lsn = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('persist_phys', true)",
    )
    .expect("physical lsn");
    let logical_lsn = create_physical(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('persist_log', 'pgoutput', false, true)",
    )
    .expect("logical lsn");
    let _ = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('dropped_before_restart')",
    );
    run(
        &mut client,
        "SELECT pg_drop_replication_slot('dropped_before_restart')",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = row_texts(
        &mut client,
        "SELECT slot_name, plugin, slot_type, database, temporary, active, restart_lsn, confirmed_flush_lsn, two_phase FROM pg_replication_slots ORDER BY slot_name",
    );
    assert_eq!(rows.len(), 2, "rows after restart: {rows:?}");
    assert_eq!(rows[0][0], "persist_log");
    assert_eq!(rows[0][1], "pgoutput");
    assert_eq!(rows[0][2], "logical");
    assert_eq!(rows[0][3], "postgres");
    assert_eq!(rows[0][4], "f");
    assert_eq!(rows[0][5], "f");
    assert_eq!(rows[0][6], logical_lsn);
    assert_eq!(rows[0][7], logical_lsn);
    assert_eq!(rows[0][8], "t");
    assert_eq!(rows[1][0], "persist_phys");
    assert_eq!(rows[1][1], "");
    assert_eq!(rows[1][2], "physical");
    assert_eq!(rows[1][6], phys_lsn);
    assert_eq!(rows[1][7], "");

    // A dropped slot stays gone after restart.
    let error = client
        .simple_query("SELECT pg_drop_replication_slot('dropped_before_restart')")
        .expect_err("dropped slot stays gone");
    assert_eq!(error.sqlstate(), Some("42704"));

    // Slots persisted before restart can be advanced and dropped.
    let target_value = parse_lsn(&logical_lsn) + 0x2000;
    let target = format_lsn(target_value);
    let results = run(
        &mut client,
        &format!("SELECT * FROM pg_replication_slot_advance('persist_log', '{target}'::pg_lsn)"),
    );
    assert_eq!(
        composite_lsn(&text(&results[0], 0, 0).expect("advance composite")).as_deref(),
        Some(target.as_str())
    );
    run(
        &mut client,
        "SELECT pg_drop_replication_slot('persist_log')",
    );
    run(
        &mut client,
        "SELECT pg_drop_replication_slot('persist_phys')",
    );
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_replication_slots").as_deref(),
        Some("0")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn publications_and_subscriptions_views() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE accounts (id int, name text)");
    run(&mut client, "CREATE TABLE orders (id int)");
    run(
        &mut client,
        "CREATE PUBLICATION pub_accounts FOR TABLE accounts WITH (publish = 'insert, update')",
    );
    run(&mut client, "CREATE PUBLICATION pub_all FOR ALL TABLES");
    run(
        &mut client,
        "CREATE PUBLICATION pub_schema FOR TABLES IN SCHEMA public",
    );

    let publications = row_texts(
        &mut client,
        "SELECT pubname, puballtables, pubinsert, pubupdate, pubdelete, pubtruncate, pubviaroot FROM pg_publication ORDER BY pubname",
    );
    assert_eq!(publications.len(), 3, "publications: {publications:?}");
    let pub_accounts = publications
        .iter()
        .find(|row| row[0] == "pub_accounts")
        .expect("pub_accounts row");
    assert_eq!(pub_accounts[1], "f");
    assert_eq!(pub_accounts[2], "t");
    assert_eq!(pub_accounts[3], "t");
    assert_eq!(pub_accounts[4], "f");
    assert_eq!(pub_accounts[5], "f");
    let pub_all = publications
        .iter()
        .find(|row| row[0] == "pub_all")
        .expect("pub_all row");
    assert_eq!(pub_all[1], "t");

    let tables = row_texts(
        &mut client,
        "SELECT pubname, schemaname, tablename FROM pg_publication_tables ORDER BY pubname, schemaname, tablename",
    );
    assert!(
        tables.contains(&vec![
            "pub_accounts".to_owned(),
            "public".to_owned(),
            "accounts".to_owned()
        ]),
        "tables: {tables:?}"
    );
    assert!(
        tables.contains(&vec![
            "pub_all".to_owned(),
            "public".to_owned(),
            "orders".to_owned()
        ]),
        "tables: {tables:?}"
    );
    assert!(
        tables.contains(&vec![
            "pub_schema".to_owned(),
            "public".to_owned(),
            "accounts".to_owned()
        ]),
        "tables: {tables:?}"
    );
    assert!(
        !tables.iter().any(|row| row[1] == "pg_catalog"),
        "system tables are not published: {tables:?}"
    );
    assert_eq!(
        tables.iter().filter(|row| row[0] == "pub_accounts").count(),
        1
    );

    let function_rows = row_texts(
        &mut client,
        "SELECT * FROM pg_get_publication_tables('pub_accounts')",
    );
    assert_eq!(function_rows.len(), 1, "function rows: {function_rows:?}");
    assert_eq!(function_rows[0][0], "(pub_accounts,public,accounts)");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_get_publication_tables('pub_all')"
        )
        .as_deref(),
        Some("2")
    );
    let error = client
        .simple_query("SELECT * FROM pg_get_publication_tables('missing_pub')")
        .expect_err("missing publication");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("does not exist"), "{error}");

    run(
        &mut client,
        "CREATE SUBSCRIPTION sub_accounts CONNECTION 'host=127.0.0.1 dbname=postgres' \
         PUBLICATION pub_accounts WITH (connect = false, slot_name = 'sub_accounts_slot')",
    );
    let rows = row_texts(
        &mut client,
        "SELECT subname, subenabled, subconninfo, subslotname, subpublications, subbinary, substream, subtwophasestate, subfailover FROM pg_subscription WHERE subname = 'sub_accounts'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], "sub_accounts");
    assert_eq!(rows[0][1], "t");
    assert_eq!(rows[0][2], "host=127.0.0.1 dbname=postgres");
    assert_eq!(rows[0][3], "sub_accounts_slot");
    assert_eq!(rows[0][4], "{pub_accounts}");
    assert_eq!(rows[0][5], "");
    assert_eq!(rows[0][6], "");
    assert_eq!(rows[0][7], "");
    assert_eq!(rows[0][8], "");

    let rel_rows = row_texts(
        &mut client,
        "SELECT srsubid, srrelid, srsubstate, srsublsn FROM pg_subscription_rel",
    );
    assert!(
        rel_rows.is_empty(),
        "no subscription rel state: {rel_rows:?}"
    );

    // New views are read-only.
    for view in ["pg_replication_slots", "pg_publication_tables"] {
        let error = client
            .simple_query(&format!("DROP TABLE {view}"))
            .expect_err("view cannot be dropped");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} drop");
        let error = client
            .simple_query(&format!("DELETE FROM {view}"))
            .expect_err("view is not writable");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} delete");
        let error = client
            .simple_query(&format!("INSERT INTO {view} VALUES (NULL)"))
            .expect_err("view is not insertable");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} insert");
    }

    // Publications and subscriptions survive a restart.
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let tables = row_texts(
        &mut client,
        "SELECT pubname, schemaname, tablename FROM pg_publication_tables WHERE pubname = 'pub_accounts'",
    );
    assert_eq!(
        tables,
        vec![vec![
            "pub_accounts".to_owned(),
            "public".to_owned(),
            "accounts".to_owned()
        ]]
    );
    let subscriptions = row_texts(
        &mut client,
        "SELECT subname, subslotname, subpublications FROM pg_subscription WHERE subname = 'sub_accounts'",
    );
    assert_eq!(
        subscriptions,
        vec![vec![
            "sub_accounts".to_owned(),
            "sub_accounts_slot".to_owned(),
            "{pub_accounts}".to_owned()
        ]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn logical_emit_message_writes_wal_and_advances() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let slot_lsn = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('emit_slot', true)",
    )
    .expect("slot lsn");

    let first = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'prefix', 'hello')",
    )
    .expect("text message lsn");
    let second = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'prefix', '\\xdeadbeef'::bytea)",
    )
    .expect("binary message lsn");
    let third = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(true, 'tx', 'transactional')",
    )
    .expect("transactional message lsn");

    let slot_value = parse_lsn(&slot_lsn);
    let first_value = parse_lsn(&first);
    let second_value = parse_lsn(&second);
    let third_value = parse_lsn(&third);
    assert!(
        first_value > slot_value,
        "first message {first} after slot {slot_lsn}"
    );
    assert!(
        second_value > first_value,
        "second message {second} after first {first}"
    );
    assert!(
        third_value > second_value,
        "third message {third} after second {second}"
    );

    // The emitted position can be used to advance the slot.
    let results = run(
        &mut client,
        &format!("SELECT * FROM pg_replication_slot_advance('emit_slot', '{second}'::pg_lsn)"),
    );
    assert_eq!(
        composite_lsn(&text(&results[0], 0, 0).expect("advance composite")).as_deref(),
        Some(second.as_str())
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT restart_lsn FROM pg_replication_slots WHERE slot_name = 'emit_slot'"
        )
        .as_deref(),
        Some(second.as_str())
    );

    run(&mut client, "SELECT pg_drop_replication_slot('emit_slot')");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temporary_slots_disappear_at_session_end() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let lsn = create_physical(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('tmp_phys', true, true)",
    )
    .expect("temporary physical lsn");
    assert!(parse_lsn(&lsn) > 0);
    let _ = create_physical(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('tmp_log', 'pgoutput', true)",
    )
    .expect("temporary logical lsn");

    let rows = row_texts(
        &mut client,
        "SELECT slot_name, slot_type, plugin, temporary, restart_lsn FROM pg_replication_slots WHERE slot_name IN ('tmp_phys', 'tmp_log') ORDER BY slot_name",
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], "tmp_log");
    assert_eq!(rows[0][1], "logical");
    assert_eq!(rows[0][2], "pgoutput");
    assert_eq!(rows[0][3], "t");
    assert_eq!(rows[1][0], "tmp_phys");
    assert_eq!(rows[1][1], "physical");
    assert_eq!(rows[1][2], "");
    assert_eq!(rows[1][3], "t");

    // Temporary slots are not written to the slot directory.
    let mut entries: Vec<String> = std::fs::read_dir(cluster.path().join("pg_replslot"))
        .map(|read_dir| {
            read_dir
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    assert!(
        !entries
            .iter()
            .any(|name| name == "tmp_phys" || name == "tmp_log"),
        "temporary slots on disk: {entries:?}"
    );

    // Dropping a temporary slot removes it immediately.
    run(&mut client, "SELECT pg_drop_replication_slot('tmp_log')");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'tmp_log'"
        )
        .as_deref(),
        Some("0")
    );

    // A new session no longer sees the remaining temporary slot.
    client.close().expect("clean termination");
    let mut second = connect(&handle);
    wait_for_count(
        &mut second,
        "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'tmp_phys'",
        "0",
    );
    let error = second
        .simple_query("SELECT pg_drop_replication_slot('tmp_phys')")
        .expect_err("temporary slot is gone");
    assert_eq!(error.sqlstate(), Some("42704"));

    // A persistent slot created in the new session survives temporary cleanup.
    let _ = create_physical(
        &mut second,
        "SELECT * FROM pg_create_physical_replication_slot('persist_after_temp', true)",
    )
    .expect("persistent lsn");
    assert_eq!(
        scalar(
            &mut second,
            "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'persist_after_temp'"
        )
        .as_deref(),
        Some("1")
    );
    run(
        &mut second,
        "SELECT pg_drop_replication_slot('persist_after_temp')",
    );

    second.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
