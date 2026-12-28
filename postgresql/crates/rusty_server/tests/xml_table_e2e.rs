//! End-to-end tests for the XML table mapping functions.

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
            "rusty_server_xml_table_{}_{}",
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

fn setup() -> (Cluster, ServerHandle, Client) {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE t (id int, name text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, NULL)");
    (cluster, handle, client)
}

#[test]
fn table_to_xml_maps_rows_and_columns() {
    let (_cluster, _handle, mut client) = setup();
    let results = run(
        &mut client,
        "SELECT table_to_xml('t'::regclass, true, false, '')",
    );
    let xml = text(&results[0], 0, 0).expect("table_to_xml returns xml");
    assert!(xml.contains("<row>"), "{xml}");
    assert!(xml.contains("<id>1</id>"), "{xml}");
    assert!(xml.contains("<name>a</name>"), "{xml}");
    assert!(xml.contains("<name xsi:nil=\"true\"/>"), "{xml}");
    assert!(
        rusty_types::xml::Xml::parse(&xml).is_ok(),
        "well-formed XML: {xml}"
    );
    assert_eq!(results[0].columns[0].type_oid, 142);
}

#[test]
fn table_to_xml_omits_nulls_when_requested() {
    let (_cluster, _handle, mut client) = setup();
    let results = run(
        &mut client,
        "SELECT table_to_xml('t'::regclass, false, false, '')",
    );
    let xml = text(&results[0], 0, 0).expect("table_to_xml returns xml");
    assert!(xml.contains("<id>1</id>"), "{xml}");
    assert!(xml.contains("<name>a</name>"), "{xml}");
    assert!(!xml.contains("xsi:nil"), "{xml}");
}

#[test]
fn query_to_xml_maps_query_rows() {
    let (_cluster, _handle, mut client) = setup();
    let results = run(
        &mut client,
        "SELECT query_to_xml('SELECT id, name FROM t ORDER BY id', true, false, '')",
    );
    let xml = text(&results[0], 0, 0).expect("query_to_xml returns xml");
    assert!(xml.contains("<row>"), "{xml}");
    assert!(xml.contains("<id>1</id>"), "{xml}");
    assert!(xml.contains("<name>a</name>"), "{xml}");
    assert!(xml.contains("<name xsi:nil=\"true\"/>"), "{xml}");
    assert!(
        rusty_types::xml::Xml::parse(&xml).is_ok(),
        "well-formed XML: {xml}"
    );
}

#[test]
fn xmlschema_functions_return_schema_documents() {
    let (_cluster, _handle, mut client) = setup();
    let table = run(
        &mut client,
        "SELECT table_to_xmlschema('t'::regclass, true, false, '')",
    );
    let table_schema = text(&table[0], 0, 0).expect("table_to_xmlschema returns xml");
    assert!(table_schema.contains("schema"), "{table_schema}");
    assert!(table_schema.contains("id"), "{table_schema}");
    assert!(table_schema.contains("name"), "{table_schema}");

    let query = run(
        &mut client,
        "SELECT query_to_xmlschema('SELECT id, name FROM t', true, false, '')",
    );
    let query_schema = text(&query[0], 0, 0).expect("query_to_xmlschema returns xml");
    assert!(query_schema.contains("schema"), "{query_schema}");
}

#[test]
fn tableforest_returns_row_elements_without_container() {
    let (_cluster, _handle, mut client) = setup();
    let results = run(
        &mut client,
        "SELECT table_to_xml('t'::regclass, false, true, 'public')",
    );
    let xml = text(&results[0], 0, 0).expect("table_to_xml returns xml");
    assert!(xml.contains("<t xmlns:xsi="), "{xml}");
    assert!(xml.contains("xmlns=\"public\""), "{xml}");
    assert!(xml.contains("<id>1</id>"), "{xml}");
    assert!(!xml.contains("<table"), "{xml}");
}

#[test]
fn schema_and_database_to_xml() {
    let (_cluster, _handle, mut client) = setup();
    let schema_results = run(
        &mut client,
        "SELECT schema_to_xml('public'::name, true, false, '')",
    );
    let schema_xml = text(&schema_results[0], 0, 0).expect("schema_to_xml returns xml");
    assert!(schema_xml.contains("<public"), "{schema_xml}");
    assert!(schema_xml.contains("<row>"), "{schema_xml}");
    assert!(schema_xml.contains("<id>1</id>"), "{schema_xml}");

    let database_results = run(&mut client, "SELECT database_to_xml(true, false, '')");
    let database_xml = text(&database_results[0], 0, 0).expect("database_to_xml returns xml");
    assert!(database_xml.contains("<postgres"), "{database_xml}");
    assert!(database_xml.contains("<public"), "{database_xml}");
    assert!(database_xml.contains("<id>1</id>"), "{database_xml}");

    let schema_schema = run(
        &mut client,
        "SELECT schema_to_xmlschema('public'::name, true, false, '')",
    );
    assert!(text(&schema_schema[0], 0, 0)
        .expect("schema_to_xmlschema returns xml")
        .contains("schema"));

    let database_schema = run(
        &mut client,
        "SELECT database_to_xmlschema(true, false, '')",
    );
    assert!(text(&database_schema[0], 0, 0)
        .expect("database_to_xmlschema returns xml")
        .contains("schema"));
}

#[test]
fn xml_and_xmlschema_combined_functions() {
    let (_cluster, _handle, mut client) = setup();
    for sql in [
        "SELECT table_to_xml_and_xmlschema('t'::regclass, true, false, '')",
        "SELECT query_to_xml_and_xmlschema('SELECT id, name FROM t', true, false, '')",
        "SELECT schema_to_xml_and_xmlschema('public'::name, true, false, '')",
        "SELECT database_to_xml_and_xmlschema(true, false, '')",
    ] {
        let results = run(&mut client, sql);
        let xml = text(&results[0], 0, 0).unwrap_or_else(|| panic!("{sql} returns xml"));
        assert!(xml.contains("schema"), "{sql}: {xml}");
        assert!(xml.contains("<id>1</id>"), "{sql}: {xml}");
    }
}

#[test]
fn cursor_to_xml_is_not_supported() {
    let (_cluster, _handle, mut client) = setup();
    let error = client
        .simple_query("SELECT cursor_to_xml('c'::text, 10, true, false, '')")
        .expect_err("cursor_to_xml reports 0A000");
    assert_eq!(error.sqlstate(), Some("0A000"));
}

#[test]
fn regression_aggregates_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT regr_count(y, x), regr_slope(y, x), regr_intercept(y, x), regr_r2(y, x) FROM (VALUES (1,1),(2,2),(3,3)) AS v(y,x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("1"));
    assert_eq!(results[0].columns[0].type_oid, 20);
    assert_eq!(results[0].columns[1].type_oid, 701);
}
