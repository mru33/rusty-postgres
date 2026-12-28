//! End-to-end tests for `ANALYZE` statistics and planner cardinality estimates.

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
            "rusty_server_analyze_stats_{}_{}",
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

fn insert_skew(client: &mut Client, table: &str) {
    let mut values = Vec::new();
    for _ in 0..90 {
        values.push("(1, 'same')".to_owned());
    }
    for id in 2..=11 {
        values.push(format!("({id}, 'other')"));
    }
    run(
        client,
        &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
    );
}

#[test]
fn analyze_uses_real_statistics_and_survives_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE skew (id int, v text)");
    insert_skew(&mut client, "skew");
    run(&mut client, "ANALYZE skew");

    let common_plan = explain_text(&mut client, "SELECT * FROM skew WHERE id = 1");
    let rare_plan = explain_text(&mut client, "SELECT * FROM skew WHERE id = 999");
    assert!(common_plan.contains("Seq Scan on skew"), "{common_plan}");
    assert!(common_plan.contains("rows="), "{common_plan}");
    assert!(rare_plan.contains("rows="), "{rare_plan}");
    assert!(!common_plan.contains("inf"), "{common_plan}");
    assert!(!common_plan.contains("NaN"), "{common_plan}");

    let common_rows = estimated_rows(&mut client, "SELECT * FROM skew WHERE id = 1");
    let rare_rows = estimated_rows(&mut client, "SELECT * FROM skew WHERE id = 999");
    assert!(
        common_rows >= 80 && common_rows <= 100,
        "id=1 estimated rows should be around 90, got {common_rows}\n{common_plan}"
    );
    assert!(
        rare_rows >= 1 && rare_rows <= 5,
        "id=999 estimated rows should be small, got {rare_rows}\n{rare_plan}"
    );
    assert!(
        common_rows > rare_rows * 10,
        "common value must be much more selective: {common_rows} vs {rare_rows}"
    );

    // Text MCV frequencies drive equality selectivity as well.
    let same_rows = estimated_rows(&mut client, "SELECT * FROM skew WHERE v = 'same'");
    assert_eq!(same_rows, 90);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let restored_common = estimated_rows(&mut client, "SELECT * FROM skew WHERE id = 1");
    let restored_rare = estimated_rows(&mut client, "SELECT * FROM skew WHERE id = 999");
    assert_eq!(restored_common, common_rows);
    assert_eq!(restored_rare, rare_rows);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn analyze_without_table_analyzes_all_user_tables() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE all_a (id int)");
    run(&mut client, "CREATE TABLE all_b (id int)");
    let first: Vec<String> = (0..80).map(|_| "(1)".to_owned()).collect();
    run(
        &mut client,
        &format!("INSERT INTO all_a VALUES {}", first.join(", ")),
    );
    let second: Vec<String> = (0..20).map(|_| "(2)".to_owned()).collect();
    run(
        &mut client,
        &format!("INSERT INTO all_a VALUES {}", second.join(", ")),
    );
    let other: Vec<String> = (0..30).map(|_| "(7)".to_owned()).collect();
    run(
        &mut client,
        &format!("INSERT INTO all_b VALUES {}", other.join(", ")),
    );

    run(&mut client, "ANALYZE");

    assert_eq!(
        estimated_rows(&mut client, "SELECT * FROM all_a WHERE id = 1"),
        80
    );
    assert_eq!(
        estimated_rows(&mut client, "SELECT * FROM all_a WHERE id = 2"),
        20
    );
    assert_eq!(
        estimated_rows(&mut client, "SELECT * FROM all_b WHERE id = 7"),
        30
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn vacuum_analyze_refreshes_statistics() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE skew_v (id int)");
    let initial: Vec<String> = (0..90)
        .map(|_| "(1)".to_owned())
        .chain((0..10).map(|_| "(2)".to_owned()))
        .collect();
    run(
        &mut client,
        &format!("INSERT INTO skew_v VALUES {}", initial.join(", ")),
    );
    run(&mut client, "ANALYZE skew_v");
    let before = estimated_rows(&mut client, "SELECT * FROM skew_v WHERE id = 999");
    assert_eq!(before, 1);

    let added: Vec<String> = (0..200).map(|_| "(999)".to_owned()).collect();
    run(
        &mut client,
        &format!("INSERT INTO skew_v VALUES {}", added.join(", ")),
    );
    run(&mut client, "VACUUM ANALYZE skew_v");

    let after = estimated_rows(&mut client, "SELECT * FROM skew_v WHERE id = 999");
    assert_eq!(after, 200);
    assert_eq!(
        estimated_rows(&mut client, "SELECT * FROM skew_v WHERE id = 1"),
        90
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
