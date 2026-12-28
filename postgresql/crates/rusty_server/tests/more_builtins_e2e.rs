//! End-to-end tests for `SYSTEM_USER`, ACL helpers, snapshot functions and
//! EXPLAIN YAML/XML output.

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
            "rusty_server_more_builtins_{}_{}",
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

fn first_value(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    text(&results[0], 0, 0)
}

fn plan_text(result: &QueryResult) -> String {
    (0..result.rows.len())
        .map(|row| text(result, row, 0).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn system_user_returns_authentication_user() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        first_value(&mut client, "SELECT system_user").as_deref(),
        Some("postgres")
    );
    assert_eq!(
        first_value(&mut client, "SELECT SYSTEM_USER").as_deref(),
        Some("postgres")
    );

    run(&mut client, "CREATE TABLE system_user_t (id int)");
    run(&mut client, "INSERT INTO system_user_t VALUES (1)");
    let from_table = run(&mut client, "SELECT system_user FROM system_user_t");
    assert_eq!(text(&from_table[0], 0, 0).as_deref(), Some("postgres"));

    run(&mut client, "CREATE ROLE app LOGIN");
    run(&mut client, "GRANT SELECT ON system_user_t TO app");
    run(&mut client, "SET ROLE app");

    let row = run(
        &mut client,
        "SELECT current_user, session_user, system_user",
    );
    assert_eq!(text(&row[0], 0, 0).as_deref(), Some("app"));
    assert_eq!(text(&row[0], 0, 1).as_deref(), Some("postgres"));
    assert_eq!(text(&row[0], 0, 2).as_deref(), Some("postgres"));

    let row = run(
        &mut client,
        "SELECT current_user, session_user, system_user FROM system_user_t",
    );
    assert_eq!(text(&row[0], 0, 0).as_deref(), Some("app"));
    assert_eq!(text(&row[0], 0, 1).as_deref(), Some("postgres"));
    assert_eq!(text(&row[0], 0, 2).as_deref(), Some("postgres"));

    run(&mut client, "RESET ROLE");
    assert_eq!(
        first_value(&mut client, "SELECT current_user, session_user, system_user").as_deref(),
        Some("postgres")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn acl_helpers_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (object_type, expected) in [
        ("r", "{postgres=arwdDxt/postgres}"),
        ("s", "{postgres=rwU/postgres}"),
        ("f", "{postgres=X/postgres}"),
        ("d", "{postgres=CTc/postgres}"),
        ("n", "{postgres=UC/postgres}"),
        ("t", "{postgres=U/postgres}"),
    ] {
        assert_eq!(
            first_value(&mut client, &format!("SELECT acldefault('{object_type}', 10)"))
                .as_deref(),
            Some(expected),
            "acldefault({object_type})"
        );
    }

    assert_eq!(
        first_value(&mut client, "SELECT aclitemeq('a=r/a', 'a=r/a')").as_deref(),
        Some("t")
    );
    assert_eq!(
        first_value(&mut client, "SELECT aclitemeq('a=r/a', 'a=w/a')").as_deref(),
        Some("f")
    );
    assert_eq!(
        first_value(&mut client, "SELECT aclitemin('a=ra/a')").as_deref(),
        Some("a=ar/a")
    );
    assert_eq!(
        first_value(&mut client, "SELECT aclitemout('a=r/a')").as_deref(),
        Some("a=r/a")
    );

    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclcontains(ARRAY['postgres=arwdDxt/postgres'::text], 'postgres=arwdDxt/postgres')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclcontains(ARRAY['postgres=ar/postgres'::text], 'postgres=arwdDxt/postgres')"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclcontains(ARRAY['=r/postgres'::text], '=r/postgres')"
        )
        .as_deref(),
        Some("t")
    );

    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclinsert(ARRAY['a=r/a'::text], 'b=r/a')"
        )
        .as_deref(),
        Some("{a=r/a,b=r/a}")
    );
    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclinsert(ARRAY['a=r/a'::text], 'a=w/a')"
        )
        .as_deref(),
        Some("{a=rw/a}")
    );
    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclcontains(aclinsert(ARRAY['a=r/a'::text], 'b=r/a'), 'b=r/a')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclremove(ARRAY['a=r/a'::text, 'b=r/a'::text], 'a=r/a')"
        )
        .as_deref(),
        Some("{b=r/a}")
    );
    assert_eq!(
        first_value(
            &mut client,
            "SELECT aclremove(ARRAY['a=r/a'::text], 'a=r/a')"
        )
        .as_deref(),
        Some("{}")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn snapshot_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let current = first_value(&mut client, "SELECT txid_current_snapshot()")
        .expect("current snapshot is not null");
    let parts: Vec<&str> = current.split(':').collect();
    assert_eq!(parts.len(), 3, "snapshot was: {current}");
    assert_eq!(
        first_value(
            &mut client,
            &format!("SELECT txid_snapshot_xmin('{current}')")
        )
        .as_deref(),
        Some(parts[0])
    );
    assert_eq!(
        first_value(
            &mut client,
            &format!("SELECT txid_snapshot_xmax('{current}')")
        )
        .as_deref(),
        Some(parts[1])
    );
    let current_xip = first_value(
        &mut client,
        &format!("SELECT txid_snapshot_xip('{current}')"),
    )
    .expect("xip array");
    assert!(current_xip.starts_with('{') && current_xip.ends_with('}'));
    if !parts[2].is_empty() {
        let expected = format!("{{{}}}", parts[2]);
        assert_eq!(current_xip, expected);
    }

    let pg_current = first_value(&mut client, "SELECT pg_current_snapshot()")
        .expect("pg_current_snapshot is not null");
    assert!(pg_current.contains(':'), "snapshot was: {pg_current}");
    assert_eq!(
        first_value(
            &mut client,
            &format!("SELECT pg_snapshot_xmin('{pg_current}')")
        )
        .as_deref(),
        Some(pg_current.split(':').next().unwrap_or(""))
    );

    // The engine installs the transaction's own snapshot for table queries.
    run(&mut client, "CREATE TABLE snapshot_t (id int)");
    run(&mut client, "INSERT INTO snapshot_t VALUES (1)");
    let engine = run(
        &mut client,
        "SELECT txid_current_snapshot(), \
                txid_snapshot_xmin(txid_current_snapshot()), \
                pg_snapshot_xmax(pg_current_snapshot()) \
         FROM snapshot_t",
    );
    let engine_snapshot = text(&engine[0], 0, 0).expect("engine snapshot is not null");
    let engine_parts: Vec<&str> = engine_snapshot.split(':').collect();
    assert_eq!(engine_parts.len(), 3, "snapshot was: {engine_snapshot}");
    assert_eq!(text(&engine[0], 0, 1).as_deref(), Some(engine_parts[0]));
    assert_eq!(text(&engine[0], 0, 2).as_deref(), Some(engine_parts[1]));

    assert_eq!(
        first_value(&mut client, "SELECT txid_snapshot_xmin('100:200:')").as_deref(),
        Some("100")
    );
    assert_eq!(
        first_value(&mut client, "SELECT txid_snapshot_xmax('100:200:')").as_deref(),
        Some("200")
    );
    assert_eq!(
        first_value(&mut client, "SELECT txid_snapshot_xip('100:200:150,160')").as_deref(),
        Some("{150,160}")
    );
    assert_eq!(
        first_value(&mut client, "SELECT pg_snapshot_xmin('100:200:')").as_deref(),
        Some("100")
    );
    assert_eq!(
        first_value(&mut client, "SELECT pg_snapshot_xmax('100:200:')").as_deref(),
        Some("200")
    );
    assert_eq!(
        first_value(&mut client, "SELECT pg_snapshot_xip('100:200:')").as_deref(),
        Some("{}")
    );

    for (sql, expected) in [
        (
            "SELECT txid_visible_in_snapshot(150, '100:200:')",
            "t",
        ),
        (
            "SELECT txid_visible_in_snapshot(100, '100:200:')",
            "t",
        ),
        (
            "SELECT txid_visible_in_snapshot(110, '100:200:')",
            "t",
        ),
        (
            "SELECT txid_visible_in_snapshot(200, '100:200:')",
            "f",
        ),
        (
            "SELECT txid_visible_in_snapshot(50, '100:200:')",
            "f",
        ),
        (
            "SELECT txid_visible_in_snapshot(150, '100:200:150')",
            "f",
        ),
        (
            "SELECT txid_visible_in_snapshot(150, '100:200:120,150')",
            "f",
        ),
    ] {
        assert_eq!(
            first_value(&mut client, sql).as_deref(),
            Some(expected),
            "{sql}"
        );
    }
    assert_eq!(
        first_value(
            &mut client,
            "SELECT txid_visible_in_snapshot(NULL, '100:200:')"
        ),
        None
    );
    assert_eq!(
        first_value(&mut client, "SELECT txid_visible_in_snapshot(150, NULL)"),
        None
    );

    assert_eq!(
        first_value(&mut client, "SELECT txid_status(100)").as_deref(),
        Some("committed")
    );
    assert_eq!(first_value(&mut client, "SELECT txid_status(0)"), None);

    let error = client
        .simple_query("SELECT txid_snapshot_xmin('not-a-snapshot')")
        .expect_err("malformed snapshot fails");
    assert_eq!(error.sqlstate(), Some("22P02"));
    let error = client
        .simple_query("SELECT txid_snapshot_xip('100:200:150,120')")
        .expect_err("unsorted xip fails");
    assert_eq!(error.sqlstate(), Some("22023"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn explain_yaml_and_xml_formats() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let yaml = run(&mut client, "EXPLAIN (FORMAT YAML) SELECT 1");
    assert_eq!(yaml[0].columns[0].name, "QUERY PLAN");
    let yaml_text = plan_text(&yaml[0]);
    assert!(yaml_text.contains("Plan"), "yaml was: {yaml_text}");
    assert!(yaml_text.contains("Node Type"), "yaml was: {yaml_text}");
    assert!(yaml_text.contains("Result"), "yaml was: {yaml_text}");
    assert!(yaml_text.contains("Startup Cost"), "yaml was: {yaml_text}");

    let xml = run(&mut client, "EXPLAIN (FORMAT XML) SELECT 1");
    assert_eq!(xml[0].columns[0].name, "QUERY PLAN");
    let xml_text = plan_text(&xml[0]);
    assert!(xml_text.contains("<explain"), "xml was: {xml_text}");
    assert!(xml_text.contains("<Plan>"), "xml was: {xml_text}");
    assert!(
        xml_text.contains("<Node-Type>Result</Node-Type>"),
        "xml was: {xml_text}"
    );
    assert!(xml_text.contains("Result"), "xml was: {xml_text}");

    let json = run(&mut client, "EXPLAIN (FORMAT JSON) SELECT 1");
    let json_text = plan_text(&json[0]);
    assert!(json_text.starts_with('['), "json was: {json_text}");
    assert!(json_text.contains("\"Plan\""), "json was: {json_text}");
    assert!(
        json_text.contains("\"Node Type\""),
        "json was: {json_text}"
    );

    let text_plan = run(&mut client, "EXPLAIN SELECT 1");
    let text_text = plan_text(&text_plan[0]);
    assert!(text_text.contains("Result"), "plan was: {text_text}");
    assert!(!text_text.trim_start().starts_with('['));
    assert!(!text_text.trim_start().starts_with('<'));

    run(&mut client, "CREATE TABLE explain_t (a int)");
    run(&mut client, "INSERT INTO explain_t VALUES (1)");
    let yaml_table = run(&mut client, "EXPLAIN (FORMAT YAML) SELECT * FROM explain_t");
    let yaml_table_text = plan_text(&yaml_table[0]);
    assert!(
        yaml_table_text.contains("Seq Scan"),
        "yaml was: {yaml_table_text}"
    );
    assert!(
        yaml_table_text.contains("Relation Name"),
        "yaml was: {yaml_table_text}"
    );
    let xml_table = run(&mut client, "EXPLAIN (FORMAT XML) SELECT * FROM explain_t");
    let xml_table_text = plan_text(&xml_table[0]);
    assert!(
        xml_table_text.contains("<Node-Type>Seq Scan</Node-Type>"),
        "xml was: {xml_table_text}"
    );
    assert!(
        xml_table_text.contains("<Relation-Name>explain_t</Relation-Name>"),
        "xml was: {xml_table_text}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
