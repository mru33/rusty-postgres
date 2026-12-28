//! End-to-end tests for COPY options and COPY of DML statements.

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
            "rusty_server_copy_options_{}_{}",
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

#[test]
fn csv_null_option_roundtrips() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE c (id int, v text)");
    client
        .copy_in(
            "COPY c FROM STDIN WITH (FORMAT csv, HEADER true, NULL 'NULL')",
            b"id,v\n1,NULL\n2,\n3,x\n4,\"NULL\"\n",
        )
        .expect("CSV COPY in with NULL option");

    let results = run(
        &mut client,
        "SELECT id, v IS NULL, v FROM c ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 4);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2), None);
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some(""));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 2, 2).as_deref(), Some("x"));
    assert_eq!(text(&results[0], 3, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 3, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 3, 2).as_deref(), Some("NULL"));

    let out = client
        .copy_out("COPY c TO STDOUT WITH (FORMAT csv, HEADER true, NULL 'NULL')")
        .expect("CSV COPY out with NULL option");
    assert_eq!(
        String::from_utf8(out.data).expect("utf-8 CSV"),
        "id,v\n1,NULL\n2,\n3,x\n4,\"NULL\"\n"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn csv_custom_quote_and_escape() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE c2 (id int, v text)");
    client
        .copy_in(
            "COPY c2 FROM STDIN WITH (FORMAT csv, QUOTE '|')",
            b"1,|a,b|\n2,|x||y|\n",
        )
        .expect("CSV COPY in with custom quote");

    let results = run(&mut client, "SELECT id, v FROM c2 ORDER BY id");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a,b"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("x|y"));

    let out = client
        .copy_out("COPY c2 TO STDOUT WITH (FORMAT csv, QUOTE '|')")
        .expect("CSV COPY out with custom quote");
    assert_eq!(
        String::from_utf8(out.data).expect("utf-8 CSV"),
        "1,|a,b|\n2,|x||y|\n"
    );

    run(&mut client, "CREATE TABLE c3 (id int, v text)");
    client
        .copy_in(
            "COPY c3 FROM STDIN WITH (FORMAT csv, QUOTE '|', ESCAPE '\\')",
            b"1,|a\\|b|\n",
        )
        .expect("CSV COPY in with custom quote and escape");
    let results = run(&mut client, "SELECT v FROM c3");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a|b"));

    let out = client
        .copy_out("COPY c3 TO STDOUT WITH (FORMAT csv, QUOTE '|', ESCAPE '\\')")
        .expect("CSV COPY out with custom quote and escape");
    assert_eq!(
        String::from_utf8(out.data).expect("utf-8 CSV"),
        "1,|a\\|b|\n"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn csv_force_quote_selects_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE fq (id int, v text)");
    run(&mut client, "INSERT INTO fq VALUES (1, 'a'), (2, NULL)");

    let out = client
        .copy_out(
            "COPY (SELECT id, v FROM fq ORDER BY id) TO STDOUT WITH (FORMAT csv, FORCE_QUOTE *)",
        )
        .expect("CSV COPY out FORCE_QUOTE *");
    assert_eq!(
        String::from_utf8(out.data).expect("utf-8 CSV"),
        "\"1\",\"a\"\n\"2\",\n"
    );

    let out = client
        .copy_out(
            "COPY (SELECT id, v FROM fq ORDER BY id) TO STDOUT WITH (FORMAT csv, FORCE_QUOTE (v))",
        )
        .expect("CSV COPY out FORCE_QUOTE column");
    assert_eq!(
        String::from_utf8(out.data).expect("utf-8 CSV"),
        "1,\"a\"\n2,\n"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn csv_force_not_null_and_force_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE fn (id int, v text)");
    client
        .copy_in(
            "COPY fn FROM STDIN WITH (FORMAT csv, NULL '', FORCE_NOT_NULL (v))",
            b"1,\n2,x\n",
        )
        .expect("CSV COPY in with FORCE_NOT_NULL");
    let results = run(&mut client, "SELECT id, v IS NULL, v FROM fn ORDER BY id");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some(""));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some("x"));

    run(&mut client, "CREATE TABLE fnull (id int, v text)");
    client
        .copy_in(
            "COPY fnull FROM STDIN WITH (FORMAT csv, FORCE_NULL (v))",
            b"1,\"\"\n",
        )
        .expect("CSV COPY in with FORCE_NULL");
    client
        .copy_in(
            "COPY fnull FROM STDIN WITH (FORMAT csv, NULL 'NULL', FORCE_NULL (v))",
            b"2,\"NULL\"\n",
        )
        .expect("CSV COPY in with NULL and FORCE_NULL");
    let results = run(
        &mut client,
        "SELECT id, v IS NULL, v FROM fnull ORDER BY id",
    );
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2), None);
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 2), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_encoding_option_is_accepted() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE enc (id int, v text)");
    client
        .copy_in(
            "COPY enc FROM STDIN WITH (FORMAT csv, ENCODING 'UTF8')",
            b"1,ok\n",
        )
        .expect("CSV COPY in with ENCODING");
    for encoding in ["UTF8", "UTF-8", "SQL_ASCII", "UNICODE"] {
        let sql = format!(
            "COPY enc TO STDOUT WITH (FORMAT csv, ENCODING '{encoding}')"
        );
        let out = client.copy_out(&sql).expect("CSV COPY out with ENCODING");
        assert_eq!(String::from_utf8(out.data).expect("utf-8 CSV"), "1,ok\n");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_text_custom_null_option() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE tn (id int, v text)");
    client
        .copy_in(
            "COPY tn FROM STDIN WITH (NULL 'NULL')",
            b"1\tNULL\n2\tx\n",
        )
        .expect("text COPY in with custom NULL");
    let results = run(&mut client, "SELECT id, v IS NULL, v FROM tn ORDER BY id");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2), None);
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some("x"));

    let out = client
        .copy_out("COPY tn TO STDOUT WITH (NULL 'NULL')")
        .expect("text COPY out with custom NULL");
    assert_eq!(
        String::from_utf8(out.data).expect("utf-8 COPY"),
        "1\tNULL\n2\tx\n"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn invalid_copy_options_report_clear_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE bad (id int, v text)");

    let error = client
        .copy_in(
            "COPY bad FROM STDIN WITH (FORMAT csv, QUOTE 'ab')",
            b"1,a\n",
        )
        .expect_err("multi-character quote is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("COPY quote must be a single one-byte character"),
        "{error}"
    );

    let error = client
        .copy_out("COPY bad TO STDOUT WITH (FORMAT text, FORCE_QUOTE *)")
        .expect_err("FORCE_QUOTE in text mode is rejected");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error.to_string().contains("COPY FORCE_QUOTE requires CSV mode"),
        "{error}"
    );

    let error = client
        .copy_in(
            "COPY bad FROM STDIN WITH (FORMAT text, FORCE_NOT_NULL (v))",
            b"1\tx\n",
        )
        .expect_err("FORCE_NOT_NULL in text mode is rejected");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let error = client
        .copy_out("COPY bad TO STDOUT WITH (ENCODING 'BOGUS')")
        .expect_err("unknown encoding is rejected");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error
            .to_string()
            .contains("COPY encoding \"BOGUS\" is not recognized"),
        "{error}"
    );

    let error = client
        .copy_out("COPY bad TO STDOUT WITH (BOGUS true)")
        .expect_err("unknown option is rejected");
    assert_eq!(error.sqlstate(), Some("0A000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_dml_returning_to_stdout_and_file() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE d (id int, v text)");

    let out = client
        .copy_out(
            "COPY (INSERT INTO d VALUES (1, 'a'), (2, 'b') RETURNING id, v) TO STDOUT",
        )
        .expect("COPY INSERT RETURNING TO STDOUT");
    assert_eq!(out.data, b"1\ta\n2\tb\n");
    assert_eq!(out.command_tag.as_deref(), Some("COPY 2"));
    let results = run(&mut client, "SELECT id, v FROM d ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    let out = client
        .copy_out(
            "COPY (INSERT INTO d VALUES (3, 'c') RETURNING id, v) TO STDOUT WITH (FORMAT csv, HEADER true)",
        )
        .expect("COPY INSERT RETURNING CSV with header");
    assert_eq!(out.data, b"id,v\n3,c\n");
    assert_eq!(out.command_tag.as_deref(), Some("COPY 1"));

    let out = client
        .copy_out(
            "COPY (INSERT INTO d VALUES (4, 'd') RETURNING *) TO STDOUT",
        )
        .expect("COPY INSERT RETURNING * TO STDOUT");
    assert_eq!(out.data, b"4\td\n");

    let out = client
        .copy_out(
            "COPY (UPDATE d SET v = 'z' WHERE id = 1 RETURNING id, v) TO STDOUT",
        )
        .expect("COPY UPDATE RETURNING TO STDOUT");
    assert_eq!(out.data, b"1\tz\n");
    let results = run(&mut client, "SELECT v FROM d WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("z"));

    let out = client
        .copy_out(
            "COPY (DELETE FROM d WHERE id = 2 RETURNING id) TO STDOUT",
        )
        .expect("COPY DELETE RETURNING TO STDOUT");
    assert_eq!(out.data, b"2\n");
    let results = run(&mut client, "SELECT id FROM d ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("4"));

    let path = std::env::temp_dir().join(format!(
        "rusty_copy_dml_{}_{}.txt",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let sql = format!(
        "COPY (INSERT INTO d VALUES (5, 'e') RETURNING id, v) TO '{}'",
        path.display()
    );
    let results = run(&mut client, &sql);
    assert_eq!(
        results.last().unwrap().command_tag.as_deref(),
        Some("COPY 1")
    );
    let written = std::fs::read(&path).expect("COPY DML file was written");
    assert_eq!(written, b"5\te\n");
    let _ = std::fs::remove_file(&path);
    let results = run(&mut client, "SELECT v FROM d WHERE id = 5");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("e"));

    let error = client
        .copy_out("COPY (INSERT INTO d VALUES (9, 'q')) TO STDOUT")
        .expect_err("COPY of DML without RETURNING is rejected");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error
            .to_string()
            .contains("COPY query must have a RETURNING clause"),
        "{error}"
    );
    let results = run(&mut client, "SELECT id FROM d WHERE id = 9");
    assert_eq!(results[0].rows.len(), 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
