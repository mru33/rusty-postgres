//! End-to-end tests for aggregate transition/final/support SQL-callable functions.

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
            "rusty_server_agg_internal_{}_{}",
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
fn float8_and_regression_support_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let r = run(&mut client, "SELECT float8_avg(float8_accum(float8_accum(NULL::float8[], 1.0::float8), 3.0::float8))::text");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("2"));

    let r = run(&mut client, "SELECT float8_stddev_samp(float8_accum(float8_accum(NULL::float8[], 1.0::float8), 3.0::float8))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - std::f64::consts::SQRT_2).abs() < 1e-9);

    let r = run(&mut client, "SELECT float8_regr_slope(float8_regr_accum(float8_regr_accum(NULL::float8[], 1.0::float8, 1.0::float8), 2.0::float8, 2.0::float8))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 1.0).abs() < 1e-9);

    let r = run(&mut client, "SELECT float8_regr_intercept(float8_regr_accum(float8_regr_accum(NULL::float8[], 2.0::float8, 1.0::float8), 4.0::float8, 3.0::float8))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 1.0).abs() < 1e-9);

    let r = run(&mut client, "SELECT float8_corr(float8_regr_accum(float8_regr_accum(NULL::float8[], 1.0::float8, 1.0::float8), 2.0::float8, 2.0::float8))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 1.0).abs() < 1e-9);
}

#[test]
fn int_and_numeric_support_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let r = run(&mut client, "SELECT int2_sum(10::int8, 2::int2)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("12"));

    let r = run(&mut client, "SELECT int4_sum(10::int8, 5::int4)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("15"));

    let r = run(&mut client, "SELECT int8_sum(10::numeric, 5::int8)::text");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("15"));

    let r = run(&mut client, "SELECT int8_avg(int4_avg_accum(int4_avg_accum(NULL::int8[], 1::int4), 3::int4))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 2.0).abs() < 1e-9);

    let r = run(&mut client, "SELECT numeric_avg(numeric_accum(numeric_accum(NULL::bytea, 1::numeric), 3::numeric))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 2.0).abs() < 1e-9);

    let r = run(&mut client, "SELECT numeric_sum(numeric_accum(numeric_accum(NULL::bytea, 1::numeric), 3::numeric))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 4.0).abs() < 1e-9);

    let r = run(&mut client, "SELECT numeric_var_samp(numeric_accum(numeric_accum(NULL::bytea, 1::numeric), 3::numeric))::text");
    let v: f64 = text(&r[0], 0, 0).unwrap().parse().unwrap();
    assert!((v - 2.0).abs() < 1e-9);
}

#[test]
fn bool_string_interval_and_array_support_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let r = run(&mut client, "SELECT booland_statefunc(true, false), boolor_statefunc(false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&r[0], 0, 1).as_deref(), Some("t"));

    let r = run(&mut client, "SELECT bool_alltrue(bool_accum(bool_accum(NULL::bytea, true), true))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT bool_anytrue(bool_accum(NULL::bytea, false))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("f"));

    let r = run(&mut client, "SELECT string_agg_finalfn(string_agg_transfn(string_agg_transfn(NULL::bytea, 'a'::text, ','::text), 'b'::text, ','::text))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("a,b"));

    // interval_sum/avg are callable (state is internal/bytea); NULL state returns NULL
    let r = run(&mut client, "SELECT interval_sum(NULL::bytea) IS NULL, interval_avg(NULL::bytea) IS NULL");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&r[0], 0, 1).as_deref(), Some("t"));

    // array_agg transition/final are callable
    let r = run(&mut client, "SELECT array_agg_finalfn(array_agg_transfn(array_agg_transfn(NULL, 1), 2), NULL)::text");
    let got = text(&r[0], 0, 0).unwrap();
    assert!(got.contains('1') && got.contains('2'));
}

#[test]
fn ordered_set_support_functions_exist() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // ordered_set_transition stores values; percentile_cont_float8_final computes.
    let r = run(&mut client, "SELECT percentile_cont_float8_final(ordered_set_transition(ordered_set_transition(NULL::bytea, 1.0::float8), 3.0::float8), 0.5::float8)::text");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("2"));

    let r = run(&mut client, "SELECT mode_final(ordered_set_transition(ordered_set_transition(ordered_set_transition(NULL::bytea, 2::int4), 2::int4), 1::int4))::text");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("2"));

    let r = run(&mut client, "SELECT rank_final(NULL::bytea, 1::int4)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("1"));
    let r = run(&mut client, "SELECT dense_rank_final(NULL::bytea, 1::int4)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("1"));
}
