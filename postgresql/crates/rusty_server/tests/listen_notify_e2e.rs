//! End-to-end tests for asynchronous LISTEN/NOTIFY delivery.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusty_client::{Client, ClientOptions, Notification, QueryResult, SslMode};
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
            "rusty_server_listen_notify_{}_{}",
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

fn pid(client: &mut Client) -> i32 {
    let results = run(client, "SELECT pg_backend_pid()");
    text(&results[0], 0, 0)
        .expect("backend pid")
        .parse()
        .expect("numeric backend pid")
}

/// Polls until `expected` notifications arrived or `timeout` expires.
fn wait_for(client: &mut Client, expected: usize, timeout: Duration) -> Vec<Notification> {
    let deadline = Instant::now() + timeout;
    let mut received = Vec::new();
    while received.len() < expected && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let poll = remaining.min(Duration::from_millis(50));
        received.extend(
            client
                .poll_notifications(poll)
                .expect("poll notifications succeeds"),
        );
    }
    received
}

#[test]
fn notify_reaches_listening_session_while_idle() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);
    let mut sender = connect(&handle);
    let sender_pid = pid(&mut sender);

    let results = run(&mut listener, "LISTEN chan1");
    assert_eq!(results[0].command_tag.as_deref(), Some("LISTEN"));
    let results = run(&mut sender, "NOTIFY chan1, 'hello'");
    assert_eq!(results[0].command_tag.as_deref(), Some("NOTIFY"));

    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(
        received,
        vec![Notification {
            process_id: sender_pid,
            channel: "chan1".to_owned(),
            payload: "hello".to_owned(),
        }]
    );

    // NOTIFY without a payload sends an empty payload.
    run(&mut sender, "NOTIFY chan1");
    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].process_id, sender_pid);
    assert_eq!(received[0].channel, "chan1");
    assert_eq!(received[0].payload, "");

    listener.close().expect("close listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn multiple_listeners_receive_and_other_channels_do_not() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener_one = connect(&handle);
    let mut listener_two = connect(&handle);
    let mut other_listener = connect(&handle);
    let mut sender = connect(&handle);
    let sender_pid = pid(&mut sender);

    run(&mut listener_one, "LISTEN chan1");
    run(&mut listener_two, "LISTEN chan1");
    run(&mut other_listener, "LISTEN chan2");
    run(&mut sender, "NOTIFY chan1, 'hello'");

    let received_one = wait_for(&mut listener_one, 1, Duration::from_secs(2));
    let received_two = wait_for(&mut listener_two, 1, Duration::from_secs(2));
    assert_eq!(
        received_one,
        vec![Notification {
            process_id: sender_pid,
            channel: "chan1".to_owned(),
            payload: "hello".to_owned(),
        }]
    );
    assert_eq!(received_two, received_one);

    let received_other = other_listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(received_other.is_empty(), "{received_other:?}");

    listener_one.close().expect("close listener one");
    listener_two.close().expect("close listener two");
    other_listener.close().expect("close other listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unlisten_and_unlisten_all_stop_delivery() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);
    let mut sender = connect(&handle);

    run(&mut listener, "LISTEN chan1");
    run(&mut sender, "NOTIFY chan1, 'before'");
    assert_eq!(
        wait_for(&mut listener, 1, Duration::from_secs(2))[0].payload,
        "before"
    );

    let results = run(&mut listener, "UNLISTEN chan1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UNLISTEN"));
    run(&mut sender, "NOTIFY chan1, 'after'");
    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(received.is_empty(), "{received:?}");

    // UNLISTEN * removes every channel subscription.
    run(&mut listener, "LISTEN chan1");
    run(&mut listener, "LISTEN chan2");
    run(&mut sender, "NOTIFY chan2, 'two'");
    assert_eq!(
        wait_for(&mut listener, 1, Duration::from_secs(2))[0].payload,
        "two"
    );

    let results = run(&mut listener, "UNLISTEN *");
    assert_eq!(results[0].command_tag.as_deref(), Some("UNLISTEN"));
    run(&mut sender, "NOTIFY chan1, 'one'");
    run(&mut sender, "NOTIFY chan2, 'three'");
    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(received.is_empty(), "{received:?}");

    listener.close().expect("close listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn multiple_notifications_keep_their_order() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);
    let mut sender = connect(&handle);

    run(&mut listener, "LISTEN chan1");
    run(&mut sender, "NOTIFY chan1, 'first'");
    run(&mut sender, "NOTIFY chan1, 'second'");
    run(&mut sender, "NOTIFY chan1, 'third'");

    let received = wait_for(&mut listener, 3, Duration::from_secs(2));
    let payloads: Vec<&str> = received.iter().map(|item| item.payload.as_str()).collect();
    assert_eq!(payloads, vec!["first", "second", "third"]);

    listener.close().expect("close listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn channel_names_fold_unquoted_and_preserve_quoted() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);
    let mut sender = connect(&handle);

    run(&mut listener, "LISTEN ChanMixed");
    run(&mut sender, "NOTIFY chanmixed, 'folded'");
    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].channel, "chanmixed");
    assert_eq!(received[0].payload, "folded");

    // Quoted identifiers preserve case, so this is a different channel.
    run(&mut sender, "NOTIFY \"ChanMixed\", 'quoted'");
    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(received.is_empty(), "{received:?}");

    run(&mut listener, "LISTEN \"ChanMixed\"");
    run(&mut sender, "NOTIFY \"ChanMixed\", 'quoted'");
    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].channel, "ChanMixed");
    assert_eq!(received[0].payload, "quoted");

    listener.close().expect("close listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn notifications_are_delivered_on_commit_and_discarded_on_rollback() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);
    let mut sender = connect(&handle);

    run(&mut listener, "LISTEN chan1");
    run(&mut sender, "BEGIN");
    let results = run(&mut sender, "NOTIFY chan1, 'tx'");
    assert_eq!(results[0].command_tag.as_deref(), Some("NOTIFY"));

    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(
        received.is_empty(),
        "notify delivered before commit: {received:?}"
    );

    run(&mut sender, "COMMIT");
    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].channel, "chan1");
    assert_eq!(received[0].payload, "tx");

    run(&mut sender, "BEGIN");
    run(&mut sender, "NOTIFY chan1, 'rb'");
    run(&mut sender, "ROLLBACK");
    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(
        received.is_empty(),
        "aborted notify was delivered: {received:?}"
    );

    listener.close().expect("close listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_notify_function_delivers_notifications() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);
    let mut sender = connect(&handle);
    let sender_pid = pid(&mut sender);

    run(&mut listener, "LISTEN chan1");
    run(&mut sender, "SELECT pg_notify('chan1', 'func')");
    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(
        received,
        vec![Notification {
            process_id: sender_pid,
            channel: "chan1".to_owned(),
            payload: "func".to_owned(),
        }]
    );

    // pg_notify() follows the same commit/rollback rules as NOTIFY.
    run(&mut sender, "BEGIN");
    run(&mut sender, "SELECT pg_notify('chan1', 'func_tx')");
    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(
        received.is_empty(),
        "pg_notify delivered before commit: {received:?}"
    );
    run(&mut sender, "COMMIT");
    let received = wait_for(&mut listener, 1, Duration::from_secs(2));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].payload, "func_tx");

    run(&mut sender, "BEGIN");
    run(&mut sender, "SELECT pg_notify('chan1', 'func_rb')");
    run(&mut sender, "ROLLBACK");
    let received = listener
        .poll_notifications(Duration::from_millis(200))
        .expect("poll notifications succeeds");
    assert!(
        received.is_empty(),
        "rolled back pg_notify was delivered: {received:?}"
    );

    listener.close().expect("close listener");
    sender.close().expect("close sender");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_listening_channels_reports_session_channels() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut listener = connect(&handle);

    let results = run(&mut listener, "SELECT pg_listening_channels()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{}"));

    run(&mut listener, "LISTEN chan1");
    run(&mut listener, "LISTEN chan2");
    let results = run(&mut listener, "SELECT pg_listening_channels()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{chan1,chan2}"));

    run(&mut listener, "UNLISTEN chan1");
    let results = run(&mut listener, "SELECT pg_listening_channels()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{chan2}"));

    run(&mut listener, "UNLISTEN *");
    let results = run(&mut listener, "SELECT pg_listening_channels()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{}"));

    listener.close().expect("close listener");
    handle.shutdown();
    handle.wait();
}
