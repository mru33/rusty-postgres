//! End-to-end tests for declarative partitioning.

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
            "rusty_server_partition_{}_{}",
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

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn error_of(client: &mut Client, sql: &str) -> String {
    let error = client.simple_query(sql).expect_err("query fails");
    format!("{error}")
}

#[test]
fn range_partitions_route_inserts_and_scan_parents() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE measurements (id int, value int) PARTITION BY RANGE (id)",
    );
    run(
        &mut client,
        "CREATE TABLE measurements_low PARTITION OF measurements FOR VALUES FROM (1) TO (100)",
    );
    run(
        &mut client,
        "CREATE TABLE measurements_high PARTITION OF measurements FOR VALUES FROM (100) TO (200)",
    );

    run(
        &mut client,
        "INSERT INTO measurements VALUES (1, 10), (50, 20), (150, 30)",
    );

    let results = run(
        &mut client,
        "SELECT id, value FROM measurements ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("150"));

    let low = run(&mut client, "SELECT count(*) FROM measurements_low");
    assert_eq!(text(&low[0], 0, 0).as_deref(), Some("2"));
    let high = run(&mut client, "SELECT count(*) FROM measurements_high");
    assert_eq!(text(&high[0], 0, 0).as_deref(), Some("1"));

    let no_partition = error_of(&mut client, "INSERT INTO measurements VALUES (500, 1)");
    assert!(no_partition.contains("23514"), "{no_partition}");
    assert!(
        no_partition.contains("no partition of relation \"measurements\" found for row"),
        "{no_partition}"
    );

    let overlap = error_of(
        &mut client,
        "CREATE TABLE measurements_overlap PARTITION OF measurements FOR VALUES FROM (50) TO (150)",
    );
    assert!(overlap.contains("42P17"), "{overlap}");
    assert!(overlap.contains("would overlap partition"), "{overlap}");

    let empty = error_of(
        &mut client,
        "CREATE TABLE measurements_empty PARTITION OF measurements FOR VALUES FROM (300) TO (200)",
    );
    assert!(empty.contains("42P17"), "{empty}");
    assert!(empty.contains("empty range bound"), "{empty}");

    let inherits = run(
        &mut client,
        "SELECT count(*) FROM pg_inherits WHERE inhparent = (SELECT oid FROM pg_class WHERE relname::text = 'measurements')",
    );
    assert_eq!(text(&inherits[0], 0, 0).as_deref(), Some("2"));

    let partitioned = run(
        &mut client,
        "SELECT partstrat, partnatts FROM pg_partitioned_table WHERE partrelid = (SELECT oid FROM pg_class WHERE relname::text = 'measurements')",
    );
    assert_eq!(text(&partitioned[0], 0, 0).as_deref(), Some("r"));
    assert_eq!(text(&partitioned[0], 0, 1).as_deref(), Some("1"));
}

#[test]
fn list_and_hash_partitions_route_inserts() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE regions (code text, name text) PARTITION BY LIST (code)",
    );
    run(
        &mut client,
        "CREATE TABLE regions_eu PARTITION OF regions FOR VALUES IN ('eu', 'uk')",
    );
    run(
        &mut client,
        "CREATE TABLE regions_us PARTITION OF regions FOR VALUES IN ('us')",
    );
    run(
        &mut client,
        "INSERT INTO regions VALUES ('eu', 'Europe'), ('us', 'United States'), ('uk', 'United Kingdom')",
    );
    let eu = run(&mut client, "SELECT count(*) FROM regions_eu");
    assert_eq!(text(&eu[0], 0, 0).as_deref(), Some("2"));
    let us = run(&mut client, "SELECT count(*) FROM regions_us");
    assert_eq!(text(&us[0], 0, 0).as_deref(), Some("1"));
    let missing = error_of(&mut client, "INSERT INTO regions VALUES ('xx', 'Unknown')");
    assert!(missing.contains("23514"), "{missing}");

    run(
        &mut client,
        "CREATE TABLE hashed (a int) PARTITION BY HASH (a)",
    );
    for remainder in 0..4 {
        run(
            &mut client,
            &format!(
                "CREATE TABLE hashed_{remainder} PARTITION OF hashed FOR VALUES WITH (MODULUS 4, REMAINDER {remainder})"
            ),
        );
    }
    for value in 1..=8 {
        run(&mut client, &format!("INSERT INTO hashed VALUES ({value})"));
    }
    // Buckets for 1..=8 are 0,2,1,3,1,3,3,1, matching PostgreSQL's hashint4
    // with the partition seed.
    let expected = [
        ("hashed_0", Some("1")),
        ("hashed_1", Some("3")),
        ("hashed_2", Some("1")),
        ("hashed_3", Some("3")),
    ];
    for (table, count) in expected {
        let results = run(&mut client, &format!("SELECT count(*) FROM {table}"));
        assert_eq!(text(&results[0], 0, 0).as_deref(), count, "{table}");
    }
    let bad_remainder = error_of(
        &mut client,
        "CREATE TABLE hashed_bad PARTITION OF hashed FOR VALUES WITH (MODULUS 4, REMAINDER 5)",
    );
    assert!(bad_remainder.contains("42P16"), "{bad_remainder}");
    assert!(
        bad_remainder.contains("remainder for hash partition must be less than modulus"),
        "{bad_remainder}"
    );
}
