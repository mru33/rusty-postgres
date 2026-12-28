//! End-to-end tests for SQL execution of all registered aggregate functions.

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
            "rusty_server_aggregate_sql_{}_{}",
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
fn boolean_aggregates_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT bool_and(x), bool_or(x), every(x) FROM (VALUES (true),(false)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("f"));
    assert_eq!(results[0].columns[0].type_oid, 16);

    let comparisons = run(
        &mut client,
        "SELECT bool_and(x > 0), bool_or(x = 2), every(x < 5) FROM (VALUES (1),(2)) AS v(x)",
    );
    assert_eq!(text(&comparisons[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&comparisons[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&comparisons[0], 0, 2).as_deref(), Some("t"));

    let empty = run(
        &mut client,
        "SELECT bool_and(x), bool_or(x), every(x) FROM (VALUES (true)) AS v(x) WHERE false",
    );
    assert_eq!(text(&empty[0], 0, 0), None);
    assert_eq!(text(&empty[0], 0, 1), None);
    assert_eq!(text(&empty[0], 0, 2), None);
}

#[test]
fn bit_aggregates_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT bit_and(x), bit_or(x), bit_xor(x) FROM (VALUES (7),(3)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("4"));
    assert_eq!(results[0].columns[0].type_oid, 23);

    let results = run(
        &mut client,
        "SELECT bit_and(x), bit_or(x), bit_xor(x) FROM (VALUES (1),(2),(4)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("7"));

    let bigint = run(
        &mut client,
        "SELECT bit_and(x), bit_or(x), bit_xor(x) FROM (VALUES (7::bigint),(3::bigint)) AS v(x)",
    );
    assert_eq!(text(&bigint[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&bigint[0], 0, 1).as_deref(), Some("7"));
    assert_eq!(text(&bigint[0], 0, 2).as_deref(), Some("4"));
    assert_eq!(bigint[0].columns[0].type_oid, 20);
}

#[test]
fn statistical_aggregates_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT stddev_pop(x), stddev_samp(x), var_pop(x), var_samp(x), stddev(x), variance(x) FROM (VALUES (1),(2),(3)) AS v(x)",
    );
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("0.8164965809277260")
    );
    assert_eq!(
        text(&results[0], 0, 1).as_deref(),
        Some("1.0000000000000000")
    );
    assert_eq!(
        text(&results[0], 0, 2).as_deref(),
        Some("0.6666666666666666")
    );
    assert_eq!(
        text(&results[0], 0, 3).as_deref(),
        Some("1.0000000000000000")
    );
    assert_eq!(
        text(&results[0], 0, 4).as_deref(),
        Some("1.0000000000000000")
    );
    assert_eq!(
        text(&results[0], 0, 5).as_deref(),
        Some("1.0000000000000000")
    );
    assert_eq!(results[0].columns[0].type_oid, 1700);

    let floats = run(
        &mut client,
        "SELECT stddev_pop(x), var_pop(x) FROM (VALUES (1.0::float8),(2.0::float8),(3.0::float8)) AS v(x)",
    );
    assert_eq!(text(&floats[0], 0, 0).as_deref(), Some("0.816496580927726"));
    assert_eq!(
        text(&floats[0], 0, 1).as_deref(),
        Some("0.6666666666666666")
    );
    assert_eq!(floats[0].columns[0].type_oid, 701);

    let correlation = run(
        &mut client,
        "SELECT corr(x, x), covar_pop(x, x), covar_samp(x, x) FROM (VALUES (1),(2),(3)) AS v(x)",
    );
    assert_eq!(text(&correlation[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(
        text(&correlation[0], 0, 1).as_deref(),
        Some("0.6666666666666666")
    );
    assert_eq!(text(&correlation[0], 0, 2).as_deref(), Some("1"));
    assert_eq!(correlation[0].columns[0].type_oid, 701);
}

#[test]
fn json_and_xml_aggregates_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT json_agg_strict(x), jsonb_agg_strict(x) FROM (VALUES (1),(NULL),(2)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("[1,2]"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("[1, 2]"));
    assert_eq!(results[0].columns[0].type_oid, 114);
    assert_eq!(results[0].columns[1].type_oid, 3802);

    let objects = run(
        &mut client,
        "SELECT json_object_agg(k, v), jsonb_object_agg(k, v), json_objectagg(k, v), jsonb_objectagg(k, v), json_object_agg_strict(k, v), jsonb_object_agg_strict(k, v), json_object_agg_unique(k, v), jsonb_object_agg_unique(k, v), json_object_agg_unique_strict(k, v), jsonb_object_agg_unique_strict(k, v) FROM (VALUES ('a', 1), ('b', NULL)) AS t(k, v)",
    );
    assert_eq!(
        text(&objects[0], 0, 0).as_deref(),
        Some(r#"{"a":1,"b":null}"#)
    );
    assert_eq!(
        text(&objects[0], 0, 1).as_deref(),
        Some(r#"{"a": 1, "b": null}"#)
    );
    assert_eq!(
        text(&objects[0], 0, 2).as_deref(),
        Some(r#"{"a":1,"b":null}"#)
    );
    assert_eq!(
        text(&objects[0], 0, 3).as_deref(),
        Some(r#"{"a": 1, "b": null}"#)
    );
    assert_eq!(text(&objects[0], 0, 4).as_deref(), Some(r#"{"a":1}"#));
    assert_eq!(text(&objects[0], 0, 5).as_deref(), Some(r#"{"a": 1}"#));
    assert_eq!(
        text(&objects[0], 0, 6).as_deref(),
        Some(r#"{"a":1,"b":null}"#)
    );
    assert_eq!(
        text(&objects[0], 0, 7).as_deref(),
        Some(r#"{"a": 1, "b": null}"#)
    );
    assert_eq!(text(&objects[0], 0, 8).as_deref(), Some(r#"{"a":1}"#));
    assert_eq!(text(&objects[0], 0, 9).as_deref(), Some(r#"{"a": 1}"#));

    let xml = run(
        &mut client,
        "SELECT xmlagg(x) FROM (VALUES (xml('<a>x</a>')), (NULL)) AS v(x)",
    );
    assert_eq!(text(&xml[0], 0, 0).as_deref(), Some("<a>x</a>"));
    assert_eq!(xml[0].columns[0].type_oid, 142);

    let cast_xml = run(
        &mut client,
        "SELECT xmlagg(x) FROM (VALUES ('<a>x</a>'::xml), (NULL)) AS v(x)",
    );
    assert_eq!(text(&cast_xml[0], 0, 0).as_deref(), Some("<a>x</a>"));
}

#[test]
fn any_value_and_range_aggregates_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT any_value(x) FROM (VALUES (NULL),(5)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(results[0].columns[0].type_oid, 23);

    let ranges = run(
        &mut client,
        "SELECT range_agg(r), multirange_agg(r), range_intersect_agg(r) FROM (VALUES ('[1,3)'::int4range), ('[2,5)'::int4range)) AS v(r)",
    );
    assert_eq!(text(&ranges[0], 0, 0).as_deref(), Some("{[1,5)}"));
    assert_eq!(text(&ranges[0], 0, 1).as_deref(), Some("{[1,5)}"));
    assert_eq!(text(&ranges[0], 0, 2).as_deref(), Some("[2,3)"));
    assert_eq!(ranges[0].columns[0].type_oid, 4451);
    assert_eq!(ranges[0].columns[1].type_oid, 4451);
    assert_eq!(ranges[0].columns[2].type_oid, 3904);
}

#[test]
fn window_aggregate_with_filter_in_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT x, count(*) FILTER (WHERE x > 1) OVER () FROM (VALUES (1),(2)) AS v(x) ORDER BY x",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("1"));

    let unordered = run(
        &mut client,
        "SELECT count(*) FILTER (WHERE id > 1) OVER () FROM (VALUES (1),(2)) AS v(id)",
    );
    assert_eq!(unordered[0].rows.len(), 2);
    assert_eq!(text(&unordered[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&unordered[0], 1, 0).as_deref(), Some("1"));
}

#[test]
fn existing_aggregates_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT count(*), count(x), sum(x), avg(x), min(x), max(x), array_agg(x), string_agg(x::text, ',') FROM (VALUES (1),(2),(3)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("6"));
    assert_eq!(
        text(&results[0], 0, 3).as_deref(),
        Some("2.0000000000000000")
    );
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 5).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 6).as_deref(), Some("{1,2,3}"));
    assert_eq!(text(&results[0], 0, 7).as_deref(), Some("1,2,3"));

    let json = run(
        &mut client,
        "SELECT json_agg(x), jsonb_agg(x) FROM (VALUES (1),(2)) AS v(x)",
    );
    assert_eq!(text(&json[0], 0, 0).as_deref(), Some("[1,2]"));
    assert_eq!(text(&json[0], 0, 1).as_deref(), Some("[1, 2]"));

    let ordered = run(
        &mut client,
        "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY x), mode() WITHIN GROUP (ORDER BY x) FROM (VALUES (1),(2),(2),(3)) AS v(x)",
    );
    assert_eq!(text(&ordered[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&ordered[0], 0, 1).as_deref(), Some("2"));

    let regression = run(
        &mut client,
        "SELECT regr_count(y, x), regr_slope(y, x), regr_intercept(y, x), regr_r2(y, x) FROM (VALUES (1,1),(2,2),(3,3)) AS v(y,x)",
    );
    assert_eq!(text(&regression[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&regression[0], 0, 1).as_deref(), Some("1"));
    assert_eq!(text(&regression[0], 0, 2).as_deref(), Some("0"));
    assert_eq!(text(&regression[0], 0, 3).as_deref(), Some("1"));

    assert_eq!(
        scalar(
            &mut client,
            "SELECT sum(x) FROM (VALUES (1),(2)) AS v(x) WHERE false"
        )
        .as_deref(),
        None
    );
}
