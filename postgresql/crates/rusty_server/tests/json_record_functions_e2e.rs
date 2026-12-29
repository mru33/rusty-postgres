//! End-to-end tests for JSON/JSONB record conversion functions.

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
            "rusty_server_json_record_{}_{}",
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

fn rows(result: &QueryResult) -> Vec<Vec<Option<String>>> {
    (0..result.rows.len())
        .map(|row| {
            (0..result.rows[row].len())
                .map(|column| text(result, row, column))
                .collect()
        })
        .collect()
}

fn column_names(result: &QueryResult) -> Vec<String> {
    result
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect()
}

#[test]
fn populate_record_with_composite_type() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TYPE mytype AS (a int, b text, c boolean)",
    );

    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(NULL::mytype, '{\"a\":1,\"b\":\"x\",\"c\":true}')",
    );
    assert_eq!(column_names(&results[0]), vec!["a", "b", "c"]);
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("1".to_owned()),
            Some("x".to_owned()),
            Some("t".to_owned()),
        ]]
    );

    // Missing keys stay NULL, extra keys are ignored.
    let results = run(
        &mut client,
        "SELECT * FROM json_populate_record(NULL::mytype, '{\"a\":2,\"extra\":\"ignored\"}')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("2".to_owned()), None, None]]
    );

    // A non-null base supplies defaults for missing keys.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(ROW(10, 'base', true)::mytype, '{\"b\":\"new\"}')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("10".to_owned()),
            Some("new".to_owned()),
            Some("t".to_owned()),
        ]]
    );

    // JSON null sets the field to SQL NULL.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(ROW(10, 'base', true)::mytype, '{\"a\":null,\"b\":null}')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![None, None, Some("t".to_owned())]]
    );

    // Scalar result and field access.
    let results = run(
        &mut client,
        "SELECT (jsonb_populate_record(NULL::mytype, '{\"a\":7,\"b\":\"z\"}')).a, \
         (jsonb_populate_record(NULL::mytype, '{\"a\":7,\"b\":\"z\"}')).b",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("7".to_owned()), Some("z".to_owned())]]
    );

    // Non-object JSON input is an error.
    let error = client
        .simple_query("SELECT * FROM jsonb_populate_record(NULL::mytype, '[1,2]')")
        .expect_err("array input is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call populate_composite on an array"),
        "{error}"
    );

    let error = client
        .simple_query("SELECT jsonb_populate_record(NULL::mytype, 'null')")
        .expect_err("scalar input is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call populate_composite on a scalar"),
        "{error}"
    );

    // Named arguments resolve like PostgreSQL's signature.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(base => NULL::mytype, from_json => '{\"a\":3}')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("3".to_owned()), None, None]]
    );

    // First argument must be a row type.
    let error = client
        .simple_query("SELECT jsonb_populate_record(1, '{\"a\":1}')")
        .expect_err("integer base is rejected");
    assert_eq!(error.sqlstate(), Some("42804"));
    assert!(
        error
            .to_string()
            .contains("first argument of jsonb_populate_record must be a row type"),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn populate_record_with_table_row_base() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (a int, b text, c boolean)");
    run(&mut client, "INSERT INTO t VALUES (1, 'base', true)");

    let results = run(
        &mut client,
        "SELECT (json_populate_record(t, '{\"a\":2}')).a, \
                (json_populate_record(t, '{\"a\":2}')).b, \
                (json_populate_record(t, '{\"a\":2}')).c FROM t",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("2".to_owned()),
            Some("base".to_owned()),
            Some("t".to_owned()),
        ]]
    );

    let results = run(
        &mut client,
        "SELECT (jsonb_populate_record(t, '{\"b\":null}')).b FROM t",
    );
    assert_eq!(rows(&results[0]), vec![vec![None]]);

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record(t, '{\"a\":9}') FROM t",
    );
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("(9,base,t)")
    );

    // The base row can also be a column reference in a FROM record function.
    let results = run(
        &mut client,
        "SELECT r.a, r.b, r.c FROM t, jsonb_populate_record(t, '{\"a\":5}') AS r",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("5".to_owned()),
            Some("base".to_owned()),
            Some("t".to_owned()),
        ]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn populate_record_with_array_and_nested_composite_fields() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE inner_t AS (x int, y text)");
    run(
        &mut client,
        "CREATE TYPE outer_t AS (id int, tags text[], inner inner_t)",
    );

    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(NULL::outer_t, \
         '{\"id\":7,\"tags\":[\"a\",\"b\"],\"inner\":{\"x\":1,\"y\":\"z\"}}')",
    );
    assert_eq!(column_names(&results[0]), vec!["id", "tags", "inner"]);
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("7".to_owned()),
            Some("{a,b}".to_owned()),
            Some("(1,z)".to_owned()),
        ]]
    );

    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(NULL::outer_t, '{\"tags\":[1,2]}')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![None, Some("{1,2}".to_owned()), None]]
    );

    // JSON strings for composite fields go through composite input syntax.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(NULL::outer_t, '{\"inner\":\"(3,w)\"}')",
    );
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("(3,w)"));

    // Non-array JSON for an array field reports PG's expected-array error.
    let error = client
        .simple_query(
            "SELECT * FROM jsonb_populate_record(NULL::outer_t, '{\"tags\":{\"a\":1}}')",
        )
        .expect_err("object for array field is rejected");
    assert_eq!(error.sqlstate(), Some("22P02"));
    assert!(error.to_string().contains("expected JSON array"), "{error}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn populate_recordset_returns_multiple_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE mytype AS (a int, b text)");

    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_recordset(NULL::mytype, \
         '[{\"a\":1,\"b\":\"x\"},{\"a\":2},{\"b\":\"z\"}]')",
    );
    assert_eq!(column_names(&results[0]), vec!["a", "b"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("x".to_owned())],
            vec![Some("2".to_owned()), None],
            vec![None, Some("z".to_owned())],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM json_populate_recordset(ROW(9, 'd')::mytype, \
         '[{\"a\":1},{\"b\":\"z\"},{\"a\":null,\"b\":null}]')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("d".to_owned())],
            vec![Some("9".to_owned()), Some("z".to_owned())],
            vec![None, None],
        ]
    );

    // Set-returning result can be filtered, aggregated and joined.
    let results = run(
        &mut client,
        "SELECT count(*), sum(r.a) FROM jsonb_to_recordset(\
         '[{\"a\":1,\"b\":\"x\"},{\"a\":2,\"b\":\"y\"}]') AS r(a int, b text)",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("2".to_owned()), Some("3".to_owned())]]
    );

    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_recordset(NULL::mytype, \
         '[{\"a\":1},{\"a\":2}]') WHERE a > 1",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("2".to_owned()), None]]
    );

    // Non-array input errors.
    let error = client
        .simple_query("SELECT * FROM jsonb_populate_recordset(NULL::mytype, '{\"a\":1}')")
        .expect_err("jsonb object is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call jsonb_populate_recordset on a non-array"),
        "{error}"
    );

    let error = client
        .simple_query("SELECT * FROM json_populate_recordset(NULL::mytype, '{\"a\":1}')")
        .expect_err("json object is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call json_populate_recordset on an object"),
        "{error}"
    );

    let error = client
        .simple_query("SELECT * FROM jsonb_populate_recordset(NULL::mytype, '[1,2]')")
        .expect_err("non-object element is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("argument of jsonb_populate_recordset must be an array of objects"),
        "{error}"
    );

    // SQL NULL produces an empty set.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_recordset(NULL::mytype, NULL::jsonb)",
    );
    assert!(results[0].rows.is_empty());

    // Set-returning form in a SELECT target list yields composite rows.
    let results = run(
        &mut client,
        "SELECT jsonb_populate_recordset(NULL::mytype, '[{\"a\":1,\"b\":\"x\"},{\"a\":2}]')",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("(1,x)".to_owned())],
            vec![Some("(2,)".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn to_record_with_column_definition_list() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM json_to_record('{\"a\":1,\"b\":\"x\",\"c\":true}') AS t(a int, b text, c boolean)",
    );
    assert_eq!(column_names(&results[0]), vec!["a", "b", "c"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(results[0].columns[1].type_oid, 25);
    assert_eq!(results[0].columns[2].type_oid, 16);
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("1".to_owned()),
            Some("x".to_owned()),
            Some("t".to_owned()),
        ]]
    );

    // Missing keys become NULL, extra keys are ignored.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_to_record('{\"a\":1,\"extra\":99}') AS t(a int, b text, c boolean)",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("1".to_owned()), None, None]]
    );

    // Scalar conversions use the declared column types.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_to_record('{\"a\":\"42\",\"n\":2.5,\"flag\":\"yes\"}') \
         AS t(a int, n numeric, flag boolean)",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("42".to_owned()),
            Some("2.5".to_owned()),
            Some("t".to_owned()),
        ]]
    );

    // Missing column definition list.
    let error = client
        .simple_query("SELECT * FROM json_to_record('{\"a\":1}')")
        .expect_err("column definition list is required");
    assert_eq!(error.sqlstate(), Some("42601"));
    assert!(
        error
            .to_string()
            .contains("a column definition list is required for functions returning \"record\""),
        "{error}"
    );

    let error = client
        .simple_query("SELECT * FROM jsonb_to_record('{\"a\":1}') AS t(a)")
        .expect_err("column alias without a type is rejected");
    assert_eq!(error.sqlstate(), Some("42601"));

    // Non-object input errors.
    let error = client
        .simple_query("SELECT * FROM json_to_record('[1,2]') AS t(a int)")
        .expect_err("json array is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call populate_composite on an array"),
        "{error}"
    );

    let error = client
        .simple_query("SELECT * FROM jsonb_to_record('\"scalar\"') AS t(a int)")
        .expect_err("jsonb scalar is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call populate_composite on a scalar"),
        "{error}"
    );

    // Column definition lists can name array and composite types.
    run(&mut client, "CREATE TYPE inner_t AS (x int, y text)");
    let results = run(
        &mut client,
        "SELECT * FROM json_to_record(\
         '{\"a\":1,\"nested\":{\"x\":2,\"y\":\"z\"},\"tags\":[\"a\",\"b\"]}') \
         AS t(a int, nested inner_t, tags text[])",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![
            Some("1".to_owned()),
            Some("(2,z)".to_owned()),
            Some("{a,b}".to_owned()),
        ]]
    );

    // Conversion error.
    let error = client
        .simple_query("SELECT * FROM json_to_record('{\"a\":\"bad\"}') AS t(a int)")
        .expect_err("invalid integer is rejected");
    assert_eq!(error.sqlstate(), Some("22P02"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn to_recordset_with_column_definition_list() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM json_to_recordset('[{\"a\":1,\"b\":\"x\"},{\"a\":2,\"b\":\"y\"}]') \
         AS t(a int, b text)",
    );
    assert_eq!(column_names(&results[0]), vec!["a", "b"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("x".to_owned())],
            vec![Some("2".to_owned()), Some("y".to_owned())],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM jsonb_to_recordset(\
         '[{\"a\":1,\"extra\":true},{\"b\":\"z\",\"a\":\"3\"}]') \
         AS t(a bigint, b text, c boolean)",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), None, None],
            vec![Some("3".to_owned()), Some("z".to_owned()), None],
        ]
    );

    // Empty array preserves the output columns.
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_to_recordset('[]') AS t(a int, b text)",
    );
    assert_eq!(column_names(&results[0]), vec!["a", "b"]);
    assert!(results[0].rows.is_empty());

    // SQL NULL produces an empty set.
    let results = run(
        &mut client,
        "SELECT * FROM json_to_recordset(NULL::json) AS t(a int)",
    );
    assert!(results[0].rows.is_empty());

    // Non-array input errors.
    let error = client
        .simple_query("SELECT * FROM jsonb_to_recordset('{\"a\":1}') AS t(a int)")
        .expect_err("jsonb object is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call jsonb_to_recordset on a non-array"),
        "{error}"
    );

    let error = client
        .simple_query("SELECT * FROM json_to_recordset('{\"a\":1}') AS t(a int)")
        .expect_err("json object is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("cannot call json_to_recordset on an object"),
        "{error}"
    );

    let error = client
        .simple_query("SELECT * FROM jsonb_to_recordset('[1,2]') AS t(a int)")
        .expect_err("array of non-objects is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("argument of jsonb_to_recordset must be an array of objects"),
        "{error}"
    );

    // Missing column definition list.
    let error = client
        .simple_query("SELECT * FROM jsonb_to_recordset('[{\"a\":1}]')")
        .expect_err("column definition list is required");
    assert_eq!(error.sqlstate(), Some("42601"));
    assert!(
        error
            .to_string()
            .contains("a column definition list is required for functions returning \"record\""),
        "{error}"
    );

    let error = client
        .simple_query("SELECT json_to_record('{\"a\":1}')")
        .expect_err("column definition list is required in target list");
    assert_eq!(error.sqlstate(), Some("42601"));
    assert!(
        error
            .to_string()
            .contains("a column definition list is required for functions returning \"record\""),
        "{error}"
    );

    let error = client
        .simple_query("SELECT json_to_recordset('[{\"a\":1}]')")
        .expect_err("column definition list is required in target list");
    assert_eq!(error.sqlstate(), Some("42601"));

    // Conversion error inside an element.
    let error = client
        .simple_query("SELECT * FROM jsonb_to_recordset('[{\"a\":\"bad\"}]') AS t(a int)")
        .expect_err("invalid integer is rejected");
    assert_eq!(error.sqlstate(), Some("22P02"));

    // The column definition list survives deparsing into a view.
    run(
        &mut client,
        "CREATE VIEW rv AS SELECT * FROM json_to_recordset('[{\"a\":7,\"b\":\"q\"}]') AS t(a int, b text)",
    );
    let results = run(&mut client, "SELECT * FROM rv");
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("7".to_owned()), Some("q".to_owned())]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn populate_record_valid_cases() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE mytype AS (a int, b text)");

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(NULL::mytype, '{\"a\":1,\"b\":\"x\"}')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(NULL::mytype, '{\"a\":1,\"extra\":2}')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(ROW(5, 'x')::mytype, '{\"b\":null}')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(NULL::mytype, '{\"a\":\"bad\"}')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(NULL::mytype, '[1,2]')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(NULL::mytype, '\"scalar\"')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT jsonb_populate_record_valid(NULL::mytype, NULL::jsonb)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    // The invalid case must not raise an error.
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn strict_null_and_conversion_error_behavior() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE mytype AS (a int, b text)");

    // populate_record with SQL NULL JSON: NULL base gives NULL, non-null base
    // is returned unchanged.
    let results = run(
        &mut client,
        "SELECT jsonb_populate_record(NULL::mytype, NULL::jsonb) IS NULL",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    let results = run(
        &mut client,
        "SELECT jsonb_populate_record(ROW(1, 'x')::mytype, NULL::jsonb)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("(1,x)"));

    // Set-returning forms with SQL NULL JSON return no rows.
    let results = run(
        &mut client,
        "SELECT count(*) FROM jsonb_populate_recordset(NULL::mytype, NULL::jsonb)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM jsonb_to_recordset(NULL::jsonb) AS t(a int)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // Non-set-returning record functions expand a NULL result to one row of
    // all-null fields.
    let results = run(
        &mut client,
        "SELECT * FROM json_to_record(NULL::json) AS t(a int, b text)",
    );
    assert_eq!(rows(&results[0]), vec![vec![None, None]]);
    let results = run(
        &mut client,
        "SELECT * FROM jsonb_populate_record(NULL::mytype, NULL::jsonb)",
    );
    assert_eq!(rows(&results[0]), vec![vec![None, None]]);

    // Conversion errors carry PostgreSQL SQLSTATEs.
    let error = client
        .simple_query("SELECT jsonb_populate_record(NULL::mytype, '{\"a\":\"bad\"}')")
        .expect_err("invalid integer is rejected");
    assert_eq!(error.sqlstate(), Some("22P02"));
    assert!(
        error
            .to_string()
            .contains("invalid input syntax for type integer"),
        "{error}"
    );

    let error = client
        .simple_query(
            "SELECT * FROM jsonb_populate_recordset(NULL::mytype, '[{\"a\":\"bad\"}]')",
        )
        .expect_err("invalid integer in recordset is rejected");
    assert_eq!(error.sqlstate(), Some("22P02"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
