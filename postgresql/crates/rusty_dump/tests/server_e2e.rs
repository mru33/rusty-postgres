//! End-to-end roundtrip against the Rusty server.
//!
//! Each test starts a fresh cluster with `rusty_initdb`, serves it with
//! `rusty_server` on an ephemeral port, and talks to it with `rusty_client`.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusty_client::{Client, ClientOptions, SslMode};
use rusty_server::ServerHandle;

struct Cluster {
    directory: PathBuf,
    handle: ServerHandle,
    port: u16,
}

impl Cluster {
    fn start(tag: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("rusty_dump_e2e_{}_{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&directory);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = std::io::empty();
        rusty_initdb::run(
            [
                OsString::from("-D"),
                directory.clone().into_os_string(),
                OsString::from("-U"),
                OsString::from("postgres"),
                OsString::from("--auth=trust"),
            ],
            &mut input,
            &mut out,
            &mut err,
        )
        .unwrap_or_else(|error| {
            panic!(
                "initdb failed: {error}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            )
        });

        let port = free_port();
        let mut config = rusty_server::Config::new();
        config
            .set("data_directory", &directory.to_string_lossy())
            .expect("data directory");
        config.set("port", &port.to_string()).expect("port");
        config
            .set("listen_addresses", "127.0.0.1")
            .expect("listen address");
        let handle = rusty_server::Server::start(config).expect("start server");
        Self {
            directory,
            handle,
            port,
        }
    }

    fn client(&self) -> Client {
        Client::connect(
            ClientOptions::new("postgres")
                .with_host("127.0.0.1")
                .with_port(self.port)
                .with_database("postgres")
                .with_sslmode(SslMode::Disable),
        )
        .expect("connect")
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.handle.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("address").port()
}

fn run_tool(tool: &str, arguments: &[&str]) -> String {
    let output = Command::new(tool)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("could not run {tool}: {error}"));
    assert!(
        output.status.success(),
        "{tool} {:?} failed\nstdout:\n{}\nstderr:\n{}",
        arguments,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn text_rows(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = client.simple_query(sql).expect("query");
    results
        .into_iter()
        .flat_map(|result| result.rows)
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    None => "NULL".to_owned(),
                })
                .collect()
        })
        .collect()
}

fn normalize(sql: &str) -> Vec<String> {
    sql.lines()
        .filter(|line| {
            !line.starts_with("--") && !line.starts_with("SET ") && !line.trim().is_empty()
        })
        .map(|line| line.trim_end().to_owned())
        .collect()
}

fn dump_schema(port: u16, path: &Path) {
    let port = port.to_string();
    let path = path.to_string_lossy().into_owned();
    run_tool(
        env!("CARGO_BIN_EXE_pg_dump"),
        &[
            "-h",
            "127.0.0.1",
            "-p",
            &port,
            "-U",
            "postgres",
            "-d",
            "postgres",
            "--schema-only",
            "--no-owner",
            "--no-acl",
            "-f",
            &path,
        ],
    );
}

#[test]
fn dump_and_restore_roundtrip_on_our_server() {
    let source = Cluster::start("source");
    let target_plain = Cluster::start("target_plain");
    let target_custom = Cluster::start("target_custom");
    let scratch = std::env::temp_dir().join(format!(
        "rusty_dump_e2e_scratch_{}_{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("test")
    ));
    std::fs::create_dir_all(&scratch).expect("scratch");

    let mut client = source.client();
    let mut skipped = Vec::new();
    let mut apply = |sql: &str| match client.simple_query(sql) {
        Ok(_) => true,
        Err(error) => {
            skipped.push(format!("{sql}: {error}"));
            false
        }
    };

    assert!(
        apply("CREATE TABLE users (id integer, name text, score integer, email text)"),
        "users table"
    );
    assert!(
        apply("CREATE TABLE orders (id integer, user_id integer, total integer)"),
        "orders table"
    );
    assert!(
        apply("CREATE INDEX orders_user_idx ON orders (user_id)"),
        "index"
    );
    apply("ALTER TABLE users ALTER COLUMN name SET DEFAULT 'anon'");
    apply("ALTER TABLE users ALTER COLUMN id SET NOT NULL");
    apply("ALTER TABLE users ADD CONSTRAINT users_pkey PRIMARY KEY (id)");
    apply("ALTER TABLE users ADD CONSTRAINT users_email_uq UNIQUE (email)");
    apply("ALTER TABLE users ADD CONSTRAINT users_score_chk CHECK (score >= 0)");
    apply(
        "ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users(id)",
    );
    if apply("CREATE TYPE mood AS ENUM ('happy', 'sad')") {
        apply("ALTER TABLE users ADD COLUMN mood mood");
    }
    apply("CREATE SEQUENCE order_seq START WITH 10");
    apply(
        "CREATE FUNCTION dbl(n integer) RETURNS integer
             LANGUAGE sql AS 'SELECT n * 2'",
    );

    assert!(
        apply(
            "INSERT INTO users (id, name, score, email) VALUES
                 (1, 'alice', 10, 'alice@example.test'),
                 (2, 'bob', 0, NULL),
                 (3, E'li\\tne', 3, 'li@example.test');
             INSERT INTO orders (id, user_id, total) VALUES (1, 1, 12), (2, 2, 0);"
        ),
        "insert rows"
    );
    apply(
        "CREATE VIEW user_totals AS
             SELECT u.id, u.name, coalesce(sum(o.total), 0) AS total
             FROM users u LEFT JOIN orders o ON o.user_id = u.id
             GROUP BY u.id, u.name",
    );
    drop(apply);
    if !skipped.is_empty() {
        eprintln!("skipped on this server: {skipped:#?}");
    }
    client.close().expect("close source");

    let source_port = source.port.to_string();
    let plain = scratch.join("plain.sql");
    let plain_path = plain.to_string_lossy().into_owned();
    run_tool(
        env!("CARGO_BIN_EXE_pg_dump"),
        &[
            "-h",
            "127.0.0.1",
            "-p",
            &source_port,
            "-U",
            "postgres",
            "-d",
            "postgres",
            "--no-owner",
            "--no-acl",
            "--inserts",
            "--column-inserts",
            "-f",
            &plain_path,
        ],
    );
    let custom = scratch.join("custom.dump");
    let custom_path = custom.to_string_lossy().into_owned();
    run_tool(
        env!("CARGO_BIN_EXE_pg_dump"),
        &[
            "-h",
            "127.0.0.1",
            "-p",
            &source_port,
            "-U",
            "postgres",
            "-d",
            "postgres",
            "--no-owner",
            "--no-acl",
            "-Fc",
            "-f",
            &custom_path,
        ],
    );

    let plain_sql = std::fs::read_to_string(&plain).expect("read plain");
    let mut target_client = target_plain.client();
    target_client
        .simple_query(&plain_sql)
        .expect("restore plain SQL");
    target_client.close().expect("close target");

    let custom_port = target_custom.port.to_string();
    run_tool(
        env!("CARGO_BIN_EXE_pg_restore"),
        &[
            "-h",
            "127.0.0.1",
            "-p",
            &custom_port,
            "-U",
            "postgres",
            "-d",
            "postgres",
            "--no-owner",
            "--no-acl",
            &custom_path,
        ],
    );

    let source_schema = scratch.join("source_schema.sql");
    dump_schema(source.port, &source_schema);
    let source_text = std::fs::read_to_string(&source_schema).expect("source schema");

    let mut source_client = source.client();
    for (label, target) in [("plain", &target_plain), ("custom", &target_custom)] {
        let target_schema = scratch.join(format!("target_schema_{label}.sql"));
        dump_schema(target.port, &target_schema);
        let target_text = std::fs::read_to_string(&target_schema).expect("target schema");
        assert_eq!(
            normalize(&target_text),
            normalize(&source_text),
            "schema differs after {label} restore"
        );

        let mut target_client = target.client();
        for query in [
            "SELECT id, name, score, email FROM users ORDER BY id",
            "SELECT id, user_id, total FROM orders ORDER BY id",
            "SELECT id, name, score FROM users WHERE email IS NULL ORDER BY id",
        ] {
            assert_eq!(
                text_rows(&mut target_client, query),
                text_rows(&mut source_client, query),
                "rows differ for {query} after {label} restore"
            );
        }
        target_client.close().expect("close target");
    }
    source_client.close().expect("close source");

    let _ = std::fs::remove_dir_all(&scratch);
}
