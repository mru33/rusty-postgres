//! End-to-end tests for catalog introspection, statistics-maintenance and
//! backup/system helper functions.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
            "rusty_server_catalog_extras_{}_{}",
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
    (0..results[0].rows.len())
        .filter_map(|row| text(&results[0], row, 0))
        .collect()
}

fn row_texts(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .map(|row| {
            (0..results[0].rows[row].len())
                .map(|col| text(&results[0], row, col).unwrap_or_default())
                .collect()
        })
        .collect()
}

fn contains_any(rows: &[String], needle: &str) -> bool {
    rows.iter().any(|row| row.contains(needle))
}

fn explain_text(client: &mut Client, sql: &str) -> String {
    let results = run(client, &format!("EXPLAIN {sql}"));
    (0..results[0].rows.len())
        .map(|row| text(&results[0], row, 0).expect("plan line present"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn estimated_rows(client: &mut Client, sql: &str) -> u64 {
    let plan = explain_text(client, sql);
    let index = plan
        .find("rows=")
        .unwrap_or_else(|| panic!("EXPLAIN output has no rows estimate: {plan}"));
    let digits: String = plan[index + "rows=".len()..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits
        .parse::<u64>()
        .unwrap_or_else(|_| panic!("could not parse rows estimate from: {plan}"))
}

// -- Extensions --------------------------------------------------------------

#[test]
fn extension_version_helpers_report_builtin_registry() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = row_texts(&mut client, "SELECT * FROM pg_available_extension_versions()");
    let plpgsql = rows
        .iter()
        .find(|row| row[0].contains("plpgsql"))
        .expect("plpgsql version row");
    let row = &plpgsql[0];
    assert!(row.contains("plpgsql"), "{row}");
    assert!(row.contains("1.0"), "{row}");
    assert!(row.contains(",t,"), "installed flag: {row}");
    assert!(row.contains("PL/pgSQL procedural language"), "{row}");

    // The extension view-style query with installed state follows DROP/CREATE.
    run(&mut client, "DROP EXTENSION plpgsql");
    let rows = column(&mut client, "SELECT * FROM pg_available_extension_versions()");
    let row = rows
        .iter()
        .find(|row| row.contains("plpgsql"))
        .expect("plpgsql row after drop");
    assert!(row.contains(",f,"), "not installed: {row}");

    run(&mut client, "CREATE EXTENSION plpgsql");

    // One version and no update scripts: PostgreSQL returns no rows.
    assert!(
        column(&mut client, "SELECT * FROM pg_extension_update_paths('plpgsql')").is_empty()
    );
    let error = client
        .simple_query("SELECT * FROM pg_extension_update_paths('missing_ext')")
        .expect_err("unknown extension");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(error.to_string().contains("is not available"), "{error}");
    let error = client
        .simple_query("SELECT * FROM pg_extension_update_paths('bad--name')")
        .expect_err("invalid extension name");
    assert_eq!(error.sqlstate(), Some("22023"));

    let error = client
        .simple_query("SELECT pg_extension_config_dump('pg_class'::regclass, '')")
        .expect_err("outside CREATE EXTENSION");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error
            .to_string()
            .contains("pg_extension_config_dump() can only be called"),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Cursors ------------------------------------------------------------------

#[test]
fn pg_cursor_function_matches_session_cursors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "DECLARE c1 SCROLL CURSOR FOR SELECT 1");
    run(&mut client, "DECLARE c2 BINARY WITH HOLD CURSOR FOR SELECT 2");
    let rows = row_texts(&mut client, "SELECT * FROM pg_cursor()");
    assert_eq!(rows.len(), 2);
    let first = rows
        .iter()
        .find(|row| row[0].contains("c1"))
        .expect("c1 row")[0]
        .clone();
    assert!(first.contains("SELECT 1"), "{first}");
    assert!(first.contains(",f,f,t,"), "holdable/binary/scrollable: {first}");
    let second = rows
        .iter()
        .find(|row| row[0].contains("c2"))
        .expect("c2 row")[0]
        .clone();
    assert!(second.contains("SELECT 2"), "{second}");
    assert!(second.contains(",t,t,f,"), "holdable/binary/scrollable: {second}");
    run(&mut client, "CLOSE c1");
    run(&mut client, "CLOSE c2");
    assert!(column(&mut client, "SELECT * FROM pg_cursor()").is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Statistics maintenance ---------------------------------------------------

#[test]
fn restore_and_clear_statistics_update_catalog_planner_and_persist() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);

        run(&mut client, "CREATE TABLE stats_t (id int, v text)");
        run(
            &mut client,
            "INSERT INTO stats_t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        );

        // Restore relation-level stats using PostgreSQL 18's variadic form.
        let result = scalar(
            &mut client,
            "SELECT pg_restore_relation_stats(\
             'schemaname', 'public', \
             'relname', 'stats_t', \
             'relpages', 7::integer, \
             'reltuples', 1234::real, \
             'relallvisible', 3::integer, \
             'relallfrozen', 2::integer)",
        );
        assert_eq!(result.as_deref(), Some("t"));
        let pg_class = row_texts(
            &mut client,
            "SELECT relpages, reltuples, relallvisible, relallfrozen \
             FROM pg_class WHERE relname = 'stats_t'",
        );
        assert_eq!(pg_class[0][0], "7");
        assert_eq!(pg_class[0][1], "1234");
        assert_eq!(pg_class[0][2], "3");
        assert_eq!(pg_class[0][3], "2");

        // Restored relation stats drive EXPLAIN's row estimate even before ANALYZE.
        let plan = explain_text(&mut client, "SELECT * FROM stats_t");
        assert!(plan.contains("rows=1234"), "{plan}");

        // Restore attribute stats as documented for PostgreSQL 18.
        let result = scalar(
            &mut client,
            "SELECT pg_restore_attribute_stats(\
             'schemaname', 'public', \
             'relname', 'stats_t', \
             'attname', 'id', \
             'inherited', false, \
             'null_frac', 0.25::real, \
             'avg_width', 8::integer, \
             'n_distinct', 1::real, \
             'most_common_vals', '{1}', \
             'most_common_freqs', ARRAY[0.5::real], \
             'histogram_bounds', '{1,3}')",
        );
        assert_eq!(result.as_deref(), Some("t"));

        let stats = row_texts(
            &mut client,
            "SELECT null_frac, avg_width, n_distinct, most_common_vals, \
                    most_common_freqs, histogram_bounds \
             FROM pg_stats WHERE tablename = 'stats_t' AND attname = 'id'",
        );
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0][0], "0.25");
        assert_eq!(stats[0][1], "8");
        assert_eq!(stats[0][2], "1");
        assert!(stats[0][3].contains('1'), "{:?}", stats[0]);
        assert!(stats[0][4].contains("0.5"), "{:?}", stats[0]);
        assert!(stats[0][5].contains('3'), "{:?}", stats[0]);

        // MCV frequency drives equality selectivity (1234 * 0.5 = 617).
        assert_eq!(
            estimated_rows(&mut client, "SELECT * FROM stats_t WHERE id = 1"),
            617
        );
        assert_eq!(
            scalar(
                &mut client,
                "SELECT count(*) FROM pg_statistic \
                 WHERE starelid = (SELECT oid FROM pg_class WHERE relname = 'stats_t')",
            )
            .as_deref(),
            Some("1")
        );

        // Convenience overloads back the relation/attnum forms.
        let result = scalar(
            &mut client,
            "SELECT pg_restore_relation_stats('stats_t'::regclass, \
             ARRAY['relpages', '4', 'reltuples', '50'])",
        );
        assert_eq!(result.as_deref(), Some("t"));
        assert_eq!(
            scalar(
                &mut client,
                "SELECT reltuples FROM pg_class WHERE relname = 'stats_t'",
            )
            .as_deref(),
            Some("50")
        );

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    // Statistics survive a restart.
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        let stats = row_texts(
            &mut client,
            "SELECT null_frac, avg_width, n_distinct \
             FROM pg_stats WHERE tablename = 'stats_t' AND attname = 'id'",
        );
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0][0], "0.25");
        assert_eq!(stats[0][1], "8");
        assert_eq!(stats[0][2], "1");
        assert_eq!(
            scalar(
                &mut client,
                "SELECT reltuples FROM pg_class WHERE relname = 'stats_t'",
            )
            .as_deref(),
            Some("50")
        );

        // Clearing an attribute removes its pg_stats row.
        run(
            &mut client,
            "SELECT pg_clear_attribute_stats('public', 'stats_t', 'id', false)",
        );
        assert_eq!(
            scalar(
                &mut client,
                "SELECT count(*) FROM pg_stats WHERE tablename = 'stats_t'",
            )
            .as_deref(),
            Some("0")
        );
        let error = client
            .simple_query(
                "SELECT pg_clear_attribute_stats('public', 'stats_t', 'missing', false)",
            )
            .expect_err("missing column");
        assert_eq!(error.sqlstate(), Some("42703"));

        // Clearing relation-level stats resets pg_class like a new table.
        run(&mut client, "SELECT pg_clear_relation_stats('public', 'stats_t')");
        let pg_class = row_texts(
            &mut client,
            "SELECT relpages, reltuples, relallvisible, relallfrozen \
             FROM pg_class WHERE relname = 'stats_t'",
        );
        assert_eq!(pg_class[0][0], "0");
        assert_eq!(pg_class[0][1], "-1");
        assert_eq!(pg_class[0][2], "0");
        assert_eq!(pg_class[0][3], "0");

        // Convenience overload for attribute stats.
        let result = scalar(
            &mut client,
            "SELECT pg_restore_attribute_stats('stats_t'::regclass, 2::smallint, \
             ARRAY['null_frac', '0.5', 'n_distinct', '2', \
                   'most_common_vals', '{a,b}', 'most_common_freqs', '{0.25,0.75}'])",
        );
        assert_eq!(result.as_deref(), Some("t"));
        let restored = row_texts(
            &mut client,
            "SELECT null_frac, n_distinct FROM pg_stats \
             WHERE tablename = 'stats_t' AND attname = 'v'",
        );
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0][0], "0.5");
        assert_eq!(restored[0][1], "2");

        run(&mut client, "SELECT pg_clear_attribute_stats('stats_t'::regclass, 2::smallint)");
        let error = client
            .simple_query("SELECT pg_clear_relation_stats('public', 'missing')")
            .expect_err("missing relation");
        assert_eq!(error.sqlstate(), Some("42P01"));
        let invalid = scalar(
            &mut client,
            "SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 'stats_t', \
             'reltuples', -2::real)",
        );
        assert_eq!(invalid.as_deref(), Some("f"));
        let error = client
            .simple_query(
                "SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 'missing', \
                 'reltuples', 1::real)",
            )
            .expect_err("missing relation");
        assert_eq!(error.sqlstate(), Some("42P01"));

        // VARIADIC array form of the PostgreSQL 18 arguments.
        let result = scalar(
            &mut client,
            "SELECT pg_restore_relation_stats(VARIADIC ARRAY[\
             'schemaname', 'public', 'relname', 'stats_t', 'reltuples', '77']::text[])",
        );
        assert_eq!(result.as_deref(), Some("t"));
        assert_eq!(
            scalar(
                &mut client,
                "SELECT reltuples FROM pg_class WHERE relname = 'stats_t'",
            )
            .as_deref(),
            Some("77")
        );

        // One-argument regclass convenience form clears relation-level stats.
        run(&mut client, "SELECT pg_clear_relation_stats('stats_t'::regclass)");
        let pg_class = row_texts(
            &mut client,
            "SELECT relpages, reltuples FROM pg_class WHERE relname = 'stats_t'",
        );
        assert_eq!(pg_class[0][0], "0");
        assert_eq!(pg_class[0][1], "-1");

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}

#[test]
fn statistics_changes_roll_back_with_the_transaction() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE rb_stats (id int)");
    run(&mut client, "INSERT INTO rb_stats VALUES (1), (2)");
    run(&mut client, "ANALYZE rb_stats");
    let before = scalar(&mut client, "SELECT reltuples FROM pg_class WHERE relname = 'rb_stats'")
        .expect("analyzed reltuples");

    run(&mut client, "BEGIN");
    let result = scalar(
        &mut client,
        "SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 'rb_stats', \
         'reltuples', 500::real)",
    );
    assert_eq!(result.as_deref(), Some("t"));
    assert_eq!(
        scalar(&mut client, "SELECT reltuples FROM pg_class WHERE relname = 'rb_stats'").as_deref(),
        Some("500")
    );
    run(&mut client, "ROLLBACK");
    assert_eq!(
        scalar(&mut client, "SELECT reltuples FROM pg_class WHERE relname = 'rb_stats'"),
        Some(before)
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Object addressing --------------------------------------------------------

fn composite(value: &str) -> Vec<String> {
    rusty_types::composite::parse(value)
        .expect("valid composite text")
        .into_iter()
        .map(|field| field.unwrap_or_default())
        .collect()
}

#[test]
fn object_address_functions_cover_supported_catalogs() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SCHEMA app");
    run(
        &mut client,
        "CREATE TABLE app.items (id int primary key CHECK (id > 0), name text)",
    );
    run(
        &mut client,
        "CREATE FUNCTION app.double_it(n int) RETURNS int LANGUAGE sql AS 'SELECT n * 2'",
    );
    run(&mut client, "CREATE TYPE app.mood AS ENUM ('ok', 'sad')");
    run(
        &mut client,
        "CREATE FUNCTION app.noop_trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_items BEFORE INSERT ON app.items FOR EACH ROW EXECUTE FUNCTION app.noop_trg()",
    );

    let table_oid = scalar(&mut client, "SELECT oid FROM pg_class WHERE relname = 'items'")
        .expect("items oid");
    let schema_oid = scalar(&mut client, "SELECT oid FROM pg_namespace WHERE nspname = 'app'")
        .expect("app oid");
    let function_oid =
        scalar(&mut client, "SELECT oid FROM pg_proc WHERE proname = 'double_it'")
            .expect("double_it oid");
    let type_oid = scalar(&mut client, "SELECT oid FROM pg_type WHERE typname = 'mood'")
        .expect("mood oid");
    let database_oid =
        scalar(&mut client, "SELECT oid FROM pg_database WHERE datname = 'postgres'")
            .expect("postgres db oid");
    let role_oid = scalar(&mut client, "SELECT oid FROM pg_authid WHERE rolname = 'postgres'")
        .expect("postgres role oid");
    let trigger_oid = scalar(&mut client, "SELECT oid FROM pg_trigger WHERE tgname = 'trg_items'")
        .expect("trigger oid");

    // Table.
    let table = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_class'::regclass, {table_oid}::oid, 0)"
            ),
        )
        .expect("table identity"),
    );
    assert_eq!(table[0], "table");
    assert_eq!(table[1], "app");
    assert_eq!(table[2], "items");
    assert_eq!(table[3], "app.items");

    // Column round trip.
    let address = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object_as_address('pg_class'::regclass, {table_oid}::oid, 1)"
            ),
        )
        .expect("column address"),
    );
    assert_eq!(address[0], "table column");
    assert_eq!(address[1], "{app,items,id}");
    assert_eq!(address[2], "{}");

    let resolved = composite(
        &scalar(
            &mut client,
            "SELECT * FROM pg_get_object_address('table column', ARRAY['app', 'items', 'id'], ARRAY[]::text[])",
        )
        .expect("column resolved"),
    );
    assert_eq!(resolved[0], "1259");
    assert_eq!(resolved[2], "1");

    // Schema.
    let schema = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_namespace'::regclass, {schema_oid}::oid, 0)"
            ),
        )
        .expect("schema identity"),
    );
    assert_eq!(schema[0], "schema");
    assert_eq!(schema[2], "app");
    assert_eq!(schema[3], "app");
    let resolved_schema = composite(
        &scalar(
            &mut client,
            "SELECT * FROM pg_get_object_address('schema', ARRAY['app'], ARRAY[]::text[])",
        )
        .expect("schema resolved"),
    );
    assert_eq!(resolved_schema[0], "2615");

    // Function.
    let function = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_proc'::regclass, {function_oid}::oid, 0)"
            ),
        )
        .expect("function identity"),
    );
    assert_eq!(function[0], "function");
    assert_eq!(function[1], "app");
    assert!(function[3].starts_with("app.double_it("), "{}", function[3]);
    let resolved_function = composite(
        &scalar(
            &mut client,
            "SELECT * FROM pg_get_object_address('function', ARRAY['app', 'double_it'], ARRAY['integer'])",
        )
        .expect("function resolved"),
    );
    assert_eq!(resolved_function[0], "1255");

    // Type.
    let type_row = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_type'::regclass, {type_oid}::oid, 0)"
            ),
        )
        .expect("type identity"),
    );
    assert_eq!(type_row[0], "type");
    assert_eq!(type_row[1], "app");
    assert_eq!(type_row[3], "app.mood");

    // Database and role.
    let database = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_database'::regclass, {database_oid}::oid, 0)"
            ),
        )
        .expect("database identity"),
    );
    assert_eq!(database[0], "database");
    assert_eq!(database[3], "postgres");
    let role = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_authid'::regclass, {role_oid}::oid, 0)"
            ),
        )
        .expect("role identity"),
    );
    assert_eq!(role[0], "role");
    assert_eq!(role[3], "postgres");

    // Trigger.
    let trigger = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_trigger'::regclass, {trigger_oid}::oid, 0)"
            ),
        )
        .expect("trigger identity"),
    );
    assert_eq!(trigger[0], "trigger");
    assert!(trigger[3].contains("trg_items on app.items"), "{}", trigger[3]);

    // Constraint (primary key on items).
    let constraint_oid = scalar(
        &mut client,
        "SELECT con.oid FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid \
         WHERE c.relname = 'items'",
    )
    .expect("constraint oid");
    let constraint = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_identify_object('pg_constraint'::regclass, {constraint_oid}::oid, 0)"
            ),
        )
        .expect("constraint identity"),
    );
    assert_eq!(constraint[0], "table constraint");
    assert!(constraint[3].contains("on app.items"), "{}", constraint[3]);

    // Trigger, type and constraint addresses round-trip through
    // pg_get_object_address().
    let trigger_resolved = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_get_object_address('trigger', ARRAY['app', 'items', 'trg_items'], ARRAY[]::text[])"
            ),
        )
        .expect("trigger resolved"),
    );
    assert_eq!(trigger_resolved[0], "2620");
    assert_eq!(trigger_resolved[1], trigger_oid);
    let type_resolved = composite(
        &scalar(
            &mut client,
            "SELECT * FROM pg_get_object_address('type', ARRAY['app', 'mood'], ARRAY[]::text[])",
        )
        .expect("type resolved"),
    );
    assert_eq!(type_resolved[0], "1247");
    assert_eq!(type_resolved[1], type_oid);
    let constraint_name = scalar(
        &mut client,
        &format!("SELECT conname FROM pg_constraint WHERE oid = {constraint_oid}::oid"),
    )
    .expect("constraint name");
    let constraint_resolved = composite(
        &scalar(
            &mut client,
            &format!(
                "SELECT * FROM pg_get_object_address('table constraint', \
                 ARRAY['app', 'items', '{constraint_name}'], ARRAY[]::text[])"
            ),
        )
        .expect("constraint resolved"),
    );
    assert_eq!(constraint_resolved[0], "2606");
    assert_eq!(constraint_resolved[1], constraint_oid);

    // Undefined object: known class yields NULL identity fields, unknown class errors.
    let missing = composite(
        &scalar(
            &mut client,
            "SELECT * FROM pg_identify_object('pg_class'::regclass, 999999::oid, 0)",
        )
        .expect("missing identity"),
    );
    assert_eq!(missing[0], "relation");
    assert_eq!(missing[1], "");
    assert_eq!(missing[2], "");
    assert_eq!(missing[3], "");
    let error = client
        .simple_query("SELECT * FROM pg_identify_object(424242::oid, 1::oid, 0)")
        .expect_err("unsupported object class");
    assert_eq!(error.sqlstate(), Some("42704"));
    let error = client
        .simple_query(
            "SELECT * FROM pg_get_object_address('nonsense', ARRAY['x'], ARRAY[]::text[])",
        )
        .expect_err("unsupported object type");
    assert_eq!(error.sqlstate(), Some("22023"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Catalog foreign keys ----------------------------------------------------

#[test]
fn catalog_foreign_keys_describe_system_catalog_graph() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = column(&mut client, "SELECT * FROM pg_get_catalog_foreign_keys()");
    assert!(rows.len() >= 20, "rows: {}", rows.len());
    assert!(
        contains_any(&rows, "pg_class"),
        "pg_class referenced"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("pg_attribute") && row.contains("pg_class") && row.contains("attrelid")),
        "pg_attribute.attrelid -> pg_class.oid"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("pg_type") && row.contains("pg_namespace") && row.contains("typnamespace")),
        "pg_type.typnamespace -> pg_namespace.oid"
    );
    assert!(
        rows.iter().any(|row| {
            let fields = composite(row);
            fields[0] == "pg_extension"
                && fields[1] == "{extconfig}"
                && fields[2] == "pg_class"
                && fields[4] == "t"
                && fields[5] == "t"
        }),
        "pg_extension.extconfig is an optional array reference to pg_class"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- File settings -----------------------------------------------------------

#[test]
fn show_all_file_settings_reads_postgresql_config_files() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = column(&mut client, "SELECT * FROM pg_show_all_file_settings()")
        .into_iter()
        .map(|row| composite(&row))
        .collect::<Vec<_>>();
    assert!(!rows.is_empty(), "initdb writes postgresql.conf");
    let port = rows
        .iter()
        .find(|row| row[3] == "port")
        .expect("port setting row");
    assert!(port[0].ends_with("postgresql.conf"), "{port:?}");
    assert!(port[1].parse::<u32>().unwrap() > 1);
    assert_eq!(port[4], "5432");
    assert_eq!(port[5], "t");
    assert_eq!(port[6], "");
    let listen = rows
        .iter()
        .find(|row| row[3] == "listen_addresses")
        .expect("listen_addresses setting row");
    assert_eq!(listen[4], "localhost");
    assert_eq!(listen[5], "t");
    assert!(rows.len() >= 10, "initdb config rows: {}", rows.len());
    assert!(rows.iter().all(|row| row[5] == "t"), "default config validates");

    // An invalid setting in postgresql.auto.conf is reported with applied=false
    // and an error message.
    let auto_conf = cluster.path().join("postgresql.auto.conf");
    let mut contents = std::fs::read_to_string(&auto_conf).expect("auto conf");
    contents.push_str("\nnot_a_real_setting = on\n");
    contents.push_str("work_mem = '64MB'\n");
    std::fs::write(&auto_conf, contents).expect("write auto conf");

    let rows = column(&mut client, "SELECT * FROM pg_show_all_file_settings()")
        .into_iter()
        .map(|row| composite(&row))
        .collect::<Vec<_>>();
    let bad = rows
        .iter()
        .find(|row| row[3] == "not_a_real_setting")
        .expect("bad row");
    assert_eq!(bad[5], "f");
    assert!(bad[6].contains("unrecognized configuration parameter"), "{bad:?}");
    let good = rows
        .iter()
        .find(|row| row[3] == "work_mem")
        .expect("good row");
    assert_eq!(good[5], "t");
    assert!(good[0].ends_with("postgresql.auto.conf"), "{good:?}");
    assert_eq!(good[4], "64MB");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Commit timestamps --------------------------------------------------------

#[test]
fn xact_commit_timestamp_reports_committed_transactions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE commit_log_test (id int)");
    run(&mut client, "INSERT INTO commit_log_test VALUES (1)");

    let last = column(&mut client, "SELECT * FROM pg_last_committed_xact()");
    assert_eq!(last.len(), 1);
    let row = &last[0];
    let xid = row
        .trim_start_matches('(')
        .split(',')
        .next()
        .expect("xid field")
        .to_owned();
    assert_ne!(xid, "");

    let timestamp = scalar(
        &mut client,
        &format!("SELECT pg_xact_commit_timestamp({xid}::xid::text::xid)"),
    );
    assert!(timestamp.is_some(), "commit timestamp for xid {xid}");

    let origin = column(
        &mut client,
        &format!("SELECT * FROM pg_xact_commit_timestamp_origin({xid}::xid::text::xid)"),
    );
    assert_eq!(origin.len(), 1);
    assert!(!origin[0].starts_with("(,"), "timestamp present: {}", origin[0]);
    assert!(origin[0].ends_with(",0)"), "{}", origin[0]);

    // Unknown / future xid returns NULL.
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_xact_commit_timestamp(999999::xid::text::xid)"
        ),
        None
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    // Recorded commit timestamps persist across a restart.
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let after_restart = scalar(
        &mut client,
        &format!("SELECT pg_xact_commit_timestamp({xid}::xid::text::xid)"),
    );
    assert_eq!(after_restart, timestamp);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Backup control -----------------------------------------------------------

#[test]
fn backup_control_tracks_label_state_and_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("SELECT * FROM pg_backup_stop()")
        .expect_err("no backup in progress");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(error.to_string().contains("backup is not in progress"), "{error}");

    assert_eq!(scalar(&mut client, "SELECT pg_is_in_backup()").as_deref(), Some("f"));
    let start = scalar(&mut client, "SELECT pg_backup_start('nightly')").expect("start lsn");
    assert!(start.contains('/'), "lsn: {start}");
    assert_eq!(scalar(&mut client, "SELECT pg_is_in_backup()").as_deref(), Some("t"));
    assert!(cluster.path().join("global").join("backup_label.state").exists());

    let error = client
        .simple_query("SELECT pg_backup_start('again')")
        .expect_err("backup already running");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(error.to_string().contains("already in progress"), "{error}");

    let stop = row_texts(&mut client, "SELECT * FROM pg_backup_stop(false)");
    assert_eq!(stop.len(), 1);
    let row = &stop[0][0];
    assert!(row.contains("START WAL LOCATION:"), "{row}");
    assert!(row.contains("LABEL: nightly"), "{row}");
    assert!(row.contains("BACKUP METHOD: streamed"), "{row}");
    assert!(!cluster.path().join("global").join("backup_label.state").exists());
    assert_eq!(scalar(&mut client, "SELECT pg_is_in_backup()").as_deref(), Some("f"));

    // Two-argument start with fast=false and the default stop form.
    let start = scalar(&mut client, "SELECT pg_backup_start('second', false)")
        .expect("start lsn");
    assert!(start.contains('/'), "lsn: {start}");
    let stop = column(&mut client, "SELECT * FROM pg_backup_stop()");
    assert_eq!(stop.len(), 1);
    assert!(stop[0].contains("LABEL: second"), "{}", stop[0]);
    assert!(cluster.path().join("global").join("backup_label.state").exists() == false);

    // A backup left in progress survives a restart and can still be stopped.
    let start = scalar(&mut client, "SELECT pg_backup_start('persisted')")
        .expect("start lsn");
    assert!(start.contains('/'), "lsn: {start}");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(scalar(&mut client, "SELECT pg_is_in_backup()").as_deref(), Some("t"));
    let stop = column(&mut client, "SELECT * FROM pg_backup_stop()");
    assert_eq!(stop.len(), 1);
    assert!(stop[0].contains("LABEL: persisted"), "{}", stop[0]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- Event trigger helpers ----------------------------------------------------

#[test]
fn event_trigger_helper_functions_use_current_event_state() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let promote = client
        .simple_query("SELECT pg_promote()")
        .expect_err("promotion requires recovery");
    assert_eq!(promote.sqlstate(), Some("55000"));
    assert!(promote.to_string().contains("recovery is not in progress"), "{promote}");

    // Outside an event trigger all helpers raise PostgreSQL's protocol error.
    for sql in [
        "SELECT * FROM pg_event_trigger_ddl_commands()",
        "SELECT * FROM pg_event_trigger_dropped_objects()",
        "SELECT pg_event_trigger_table_rewrite_oid()",
        "SELECT pg_event_trigger_table_rewrite_reason()",
    ] {
        let error = client.simple_query(sql).expect_err("outside event trigger");
        assert_eq!(error.sqlstate(), Some("39P03"), "{sql}: {error}");
    }

    run(&mut client, "CREATE TABLE et_log (msg text)");
    run(&mut client, "CREATE TABLE et_target (id int)");
    run(
        &mut client,
        "CREATE FUNCTION et_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO et_log VALUES ('tag:' || TG_TAG); \
           INSERT INTO et_log SELECT 'ddl:' || count(*) FROM pg_event_trigger_ddl_commands(); \
           RETURN NULL; \
         END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION et_drop() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO et_log SELECT 'drop:' || count(*) FROM pg_event_trigger_dropped_objects(); \
           RETURN NULL; \
         END $$",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_ddl_trg ON ddl_command_end \
         WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION et_ddl()",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_drop_trg ON sql_drop EXECUTE FUNCTION et_drop()",
    );
    run(&mut client, "CREATE TABLE et_created (id int)");
    let log = column(&mut client, "SELECT msg FROM et_log ORDER BY msg");
    assert!(contains_any(&log, "tag:CREATE TABLE"), "log: {log:?}");
    assert!(contains_any(&log, "ddl:1"), "log: {log:?}");

    run(&mut client, "DROP TABLE et_target");
    let log = column(&mut client, "SELECT msg FROM et_log ORDER BY msg");
    assert!(contains_any(&log, "drop:1"), "log: {log:?}");

    // table_rewrite event exposes the rewritten relation and a non-zero reason.
    run(
        &mut client,
        "CREATE FUNCTION et_rewrite() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO et_log VALUES ('rewrite:' || pg_event_trigger_table_rewrite_oid()::text \
                                      || ':' || pg_event_trigger_table_rewrite_reason()::text); \
           RETURN NULL; \
         END $$",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_rewrite_trg ON table_rewrite EXECUTE FUNCTION et_rewrite()",
    );
    let rewrite_oid = scalar(&mut client, "SELECT oid FROM pg_class WHERE relname = 'et_target'");
    assert!(rewrite_oid.is_none());
    let created_oid = scalar(&mut client, "SELECT oid FROM pg_class WHERE relname = 'et_created'")
        .expect("et_created oid");
    run(&mut client, "ALTER TABLE et_created ALTER COLUMN id TYPE bigint");
    let log = column(&mut client, "SELECT msg FROM et_log ORDER BY msg");
    assert!(
        log.iter()
            .any(|msg| msg.starts_with("rewrite:") && msg.contains(&created_oid) && !msg.ends_with(":0")),
        "log: {log:?}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
