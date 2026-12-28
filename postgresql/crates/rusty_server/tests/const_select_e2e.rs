//! End-to-end tests for constant SELECT expressions.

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
            "rusty_server_const_select_{}_{}",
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
    text(&results[0], 0, 0)
}

#[test]
fn case_expressions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT CASE WHEN true THEN 1 ELSE 2 END").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT CASE WHEN false THEN 1 ELSE 2 END").as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT CASE WHEN false THEN 1 END"),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT CASE WHEN NULL THEN 1 ELSE 2 END"
        )
        .as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END"
        )
        .as_deref(),
        Some("b")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT CASE NULL WHEN NULL THEN 1 ELSE 2 END"
        )
        .as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT CASE WHEN 1 < 2 THEN 'yes' ELSE 'no' END"
        )
        .as_deref(),
        Some("yes")
    );

    let results = run(
        &mut client,
        "SELECT CASE WHEN false THEN 1 ELSE 2 END",
    );
    assert_eq!(results[0].columns[0].name, "case");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn coalesce_nullif_greatest_least() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT COALESCE(NULL, 1)").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT COALESCE(NULL, NULL)"),
        None
    );
    assert_eq!(
        scalar(&mut client, "SELECT COALESCE(NULL, 1, 2)").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT COALESCE(1, 1 / 0)").as_deref(),
        Some("1")
    );

    assert_eq!(scalar(&mut client, "SELECT NULLIF(1, 1)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT NULLIF(1, 2)").as_deref(),
        Some("1")
    );
    assert_eq!(scalar(&mut client, "SELECT NULLIF(NULL, 1)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT NULLIF(1, NULL)").as_deref(),
        Some("1")
    );

    assert_eq!(
        scalar(&mut client, "SELECT GREATEST(1, 2, 3)").as_deref(),
        Some("3")
    );
    assert_eq!(
        scalar(&mut client, "SELECT GREATEST(NULL, 2)").as_deref(),
        Some("2")
    );
    assert_eq!(scalar(&mut client, "SELECT GREATEST(NULL, NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT GREATEST('a', 'b')").as_deref(),
        Some("b")
    );
    assert_eq!(
        scalar(&mut client, "SELECT LEAST(1, 2, 3)").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT LEAST(NULL, 2, 3)").as_deref(),
        Some("2")
    );
    assert_eq!(scalar(&mut client, "SELECT LEAST(NULL, NULL)"), None);

    let results = run(&mut client, "SELECT GREATEST(1, 2, 3)");
    assert_eq!(results[0].columns[0].name, "greatest");
    let results = run(&mut client, "SELECT COALESCE(NULL, 1)");
    assert_eq!(results[0].columns[0].name, "coalesce");
    let results = run(&mut client, "SELECT NULLIF(1, 2)");
    assert_eq!(results[0].columns[0].name, "nullif");
    let results = run(&mut client, "SELECT LEAST(1, 2)");
    assert_eq!(results[0].columns[0].name, "least");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn in_list_and_between() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT 1 IN (1, 2, 3)").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 4 IN (1, 2, 3)").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 NOT IN (2, 3)").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 IN (2, NULL)"),
        None
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 NOT IN (2, NULL)"),
        None
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 IN (1, NULL)").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 NOT IN (1, NULL)").as_deref(),
        Some("f")
    );
    assert_eq!(scalar(&mut client, "SELECT NULL IN (1, 2)"), None);
    assert_eq!(scalar(&mut client, "SELECT NULL NOT IN (1, 2)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT 'a' IN ('a', 'b')").as_deref(),
        Some("t")
    );

    assert_eq!(
        scalar(&mut client, "SELECT 2 BETWEEN 1 AND 3").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 2 NOT BETWEEN 1 AND 3").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 4 BETWEEN 1 AND 3").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 2 BETWEEN SYMMETRIC 3 AND 1").as_deref(),
        Some("t")
    );
    assert_eq!(scalar(&mut client, "SELECT NULL BETWEEN 1 AND 3"), None);
    assert_eq!(
        scalar(&mut client, "SELECT 2 BETWEEN 1 AND NULL"),
        None
    );
    assert_eq!(
        scalar(&mut client, "SELECT 2 BETWEEN 3 AND NULL").as_deref(),
        Some("f")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn like_ilike_and_similar_to() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT 'abc' LIKE 'a%'").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' LIKE 'A%'").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' ILIKE 'A%'").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' NOT LIKE 'b%'").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' LIKE 'b%'").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' NOT ILIKE 'A%'").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'a%b' LIKE 'a!%b' ESCAPE '!'").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'axb' LIKE 'a!%b' ESCAPE '!'").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'a_b' LIKE 'a!%b' ESCAPE '!'").as_deref(),
        Some("f")
    );
    assert_eq!(scalar(&mut client, "SELECT NULL LIKE 'a%'"), None);
    assert_eq!(scalar(&mut client, "SELECT 'abc' LIKE NULL"), None);
    assert_eq!(scalar(&mut client, "SELECT 'abc' NOT LIKE NULL"), None);
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' SIMILAR TO 'a(b|c)c'").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' NOT SIMILAR TO 'x%'").as_deref(),
        Some("t")
    );

    let error = client
        .simple_query("SELECT 'abc' LIKE 'a%!' ESCAPE '!'")
        .expect_err("trailing escape is an error");
    assert_eq!(error.sqlstate(), Some("22025"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn typed_literals_and_casts() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT date '2024-01-01'").as_deref(),
        Some("2024-01-01")
    );
    assert_eq!(
        scalar(&mut client, "SELECT timestamp '2024-01-01 12:30:00'").as_deref(),
        Some("2024-01-01 12:30:00")
    );
    assert_eq!(
        scalar(&mut client, "SELECT time '12:30:00'").as_deref(),
        Some("12:30:00")
    );
    assert_eq!(
        scalar(&mut client, "SELECT interval '1 day'").as_deref(),
        Some("1 day")
    );
    assert_eq!(
        scalar(&mut client, "SELECT interval '1' day").as_deref(),
        Some("1 day")
    );
    assert_eq!(
        scalar(&mut client, "SELECT interval '2' hour").as_deref(),
        Some("02:00:00")
    );
    assert_eq!(
        scalar(&mut client, "SELECT numeric '1.5'").as_deref(),
        Some("1.5")
    );
    assert_eq!(
        scalar(&mut client, "SELECT boolean 't'").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT integer '42'").as_deref(),
        Some("42")
    );

    let combined = scalar(
        &mut client,
        "SELECT date '2024-01-01' + interval '1 day'",
    )
    .expect("date plus interval is not null");
    assert!(combined.contains("2024-01-02"), "unexpected value {combined:?}");

    let results = run(&mut client, "SELECT date '2024-01-01'");
    assert_eq!(results[0].columns[0].name, "date");
    let results = run(&mut client, "SELECT interval '1 day'");
    assert_eq!(results[0].columns[0].name, "interval");

    let results = run(
        &mut client,
        "SELECT 1::int2, 1::int8, 1::float4, 1::numeric(5,2)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("1.00"));
    let oids: Vec<i32> = results[0]
        .columns
        .iter()
        .map(|column| column.type_oid)
        .collect();
    assert_eq!(oids, vec![21, 20, 700, 1700]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn subquery_expressions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT (SELECT 1)").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT (SELECT 1 + 2)").as_deref(),
        Some("3")
    );
    assert_eq!(scalar(&mut client, "SELECT (SELECT NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT EXISTS (SELECT 1)").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT EXISTS (SELECT 1, 2)").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 IN (SELECT 1)").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 3 IN (SELECT 1)").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 NOT IN (SELECT 1)").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1 IN (SELECT NULL)"),
        None
    );
    assert_eq!(
        scalar(&mut client, "SELECT ARRAY(SELECT 1)").as_deref(),
        Some("{1}")
    );

    let error = client
        .simple_query("SELECT (SELECT 1 FROM missing)")
        .expect_err("subqueries with FROM are unsupported");
    assert_eq!(error.sqlstate(), Some("0A000"));
    let error = client
        .simple_query("SELECT EXISTS (SELECT 1 WHERE false)")
        .expect_err("subqueries with WHERE are unsupported");
    assert_eq!(error.sqlstate(), Some("0A000"));
    let error = client
        .simple_query("SELECT (SELECT 1, 2)")
        .expect_err("scalar subquery must return one column");
    assert_eq!(error.sqlstate(), Some("42601"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn session_functions_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert!(scalar(&mut client, "SELECT current_setting('work_mem')").is_some());
    assert_eq!(
        scalar(&mut client, "SELECT current_user").as_deref(),
        Some("postgres")
    );
    assert_eq!(
        scalar(&mut client, "SELECT current_schema").as_deref(),
        Some("public")
    );
    let pid = scalar(&mut client, "SELECT pg_backend_pid()").expect("backend pid");
    assert!(pid.parse::<i32>().expect("numeric backend pid") > 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
