//! End-to-end tests for configuration-aware text search functions.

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
            "rusty_server_utility_{}_{}",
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
    if results.is_empty() || results[0].rows.is_empty() {
        return None;
    }
    text(&results[0], 0, 0)
}

#[test]
fn english_configuration_stems_and_preserves_positions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'a fat cat sat on a mat and ate a fat rat')"
        )
        .as_deref(),
        Some("'ate':9 'cat':3 'fat':2,11 'mat':7 'rat':12 'sat':4")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('simple', 'a fat cat sat on a mat and ate a fat rat')"
        )
        .as_deref(),
        Some("'a':1,6,10 'and':8 'ate':9 'cat':3 'fat':2,11 'mat':7 'on':5 'rat':12 'sat':4")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'The fat cat sat on a mat and ate a fat rat')"
        )
        .as_deref(),
        Some("'ate':9 'cat':3 'fat':2,11 'mat':7 'rat':12 'sat':4")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'a fat cat sat on a mat and ate a fat rat') @@ to_tsquery('english', 'fat & rat')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'a fat cat sat on a mat and ate a fat rat') @@ to_tsquery('english', 'fat & dog')"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'The cats are running') @@ to_tsquery('english', 'cats')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'The cats are running') @@ to_tsquery('english', 'run')"
        )
        .as_deref(),
        Some("t")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn configured_query_constructors_and_websearch_rules() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT plainto_tsquery('english', 'the fat cats')"
        )
        .as_deref(),
        Some("'fat' & 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT phraseto_tsquery('english', 'the fat cats')"
        )
        .as_deref(),
        Some("'fat' <-> 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT phraseto_tsquery('english', 'fat and cats')"
        )
        .as_deref(),
        Some("'fat' <2> 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsquery('english', 'the fat cats')"
        )
        .as_deref(),
        Some("'fat' & 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsquery('english', 'cats & the')"
        )
        .as_deref(),
        Some("'cat'")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsquery('english', 'the')").as_deref(),
        Some("")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT websearch_to_tsquery('english', 'fat cats')"
        )
        .as_deref(),
        Some("'fat' & 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT websearch_to_tsquery('english', '\"fat cats\"')"
        )
        .as_deref(),
        Some("'fat' <-> 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT websearch_to_tsquery('english', '\"fat and cats\"')"
        )
        .as_deref(),
        Some("'fat' <2> 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT websearch_to_tsquery('english', '\"sad cat\" or \"fat rat\"')"
        )
        .as_deref(),
        Some("'sad' <-> 'cat' | 'fat' <-> 'rat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT websearch_to_tsquery('english', 'fat -\"red rat\"')"
        )
        .as_deref(),
        Some("'fat' & !('red' <-> 'rat')")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'fat cat') @@ phraseto_tsquery('english', 'fat cat')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('english', 'fat cat') @@ phraseto_tsquery('english', 'cat fat')"
        )
        .as_deref(),
        Some("f")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn custom_configuration_ddl_is_used_by_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TEXT SEARCH DICTIONARY mydict (TEMPLATE = simple, STOPWORDS = english)",
    );
    run(
        &mut client,
        "CREATE TEXT SEARCH CONFIGURATION mycfg (PARSER = default)",
    );
    run(
        &mut client,
        "ALTER TEXT SEARCH CONFIGURATION mycfg ADD MAPPING FOR asciiword WITH mydict",
    );

    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('mycfg', 'The fat cats')"
        )
        .as_deref(),
        Some("'cats':3 'fat':2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsquery('mycfg', 'cats')").as_deref(),
        Some("'cats'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('mycfg', 'The fat cats') @@ to_tsquery('mycfg', 'cats')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('mycfg', 'The fat cats') @@ to_tsquery('mycfg', 'cat')"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT plainto_tsquery('mycfg', 'The fat cats')"
        )
        .as_deref(),
        Some("'fat' & 'cats'")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector('mycfg', '42 cats')").as_deref(),
        Some("'cats':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector('mycfg', 'The')").as_deref(),
        Some("")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT json_to_tsvector('english', '{\"doc\": \"The fat cats\"}'::json)"
        )
        .as_deref(),
        Some("'cat':4 'doc':1 'fat':3")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn default_text_search_config_drives_one_argument_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector('The fat cats')").as_deref(),
        Some("'cats':3 'fat':2 'the':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT plainto_tsquery('the fat cats')").as_deref(),
        Some("'the' & 'fat' & 'cats'")
    );

    run(&mut client, "SET default_text_search_config = 'english'");

    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector('The fat cats')").as_deref(),
        Some("'cat':3 'fat':2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsquery('cats')").as_deref(),
        Some("'cat'")
    );
    assert_eq!(
        scalar(&mut client, "SELECT plainto_tsquery('the fat cats')").as_deref(),
        Some("'fat' & 'cat'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('The fat cats') @@ to_tsquery('cats')"
        )
        .as_deref(),
        Some("t")
    );

    run(&mut client, "SET default_text_search_config = 'pg_catalog.simple'");

    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector('The fat cats')").as_deref(),
        Some("'cats':3 'fat':2 'the':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsquery('cats')").as_deref(),
        Some("'cats'")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn configuration_resolution_by_oid_schema_and_unknown_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector((SELECT oid FROM pg_ts_config WHERE cfgname = 'english')::regconfig, 'cats')"
        )
        .as_deref(),
        Some("'cat':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector('3749'::regconfig, 'cats')").as_deref(),
        Some("'cat':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector(3749::oid, 'cats')").as_deref(),
        Some("'cat':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsvector(3749, 'cats')").as_deref(),
        Some("'cat':1")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('pg_catalog.english', 'cats')"
        )
        .as_deref(),
        Some("'cat':1")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('\"pg_catalog\".\"english\"', 'cats')"
        )
        .as_deref(),
        Some("'cat':1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsquery('pg_catalog.english', 'cats')").as_deref(),
        Some("'cat'")
    );

    let error = client
        .simple_query("SELECT to_tsvector('no_such_config', 'x')")
        .expect_err("unknown configuration fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert_eq!(
        error.to_string(),
        "ERROR 42704: text search configuration \"no_such_config\" does not exist"
    );
    let error = client
        .simple_query("SELECT to_tsquery('no_such_config', 'x')")
        .expect_err("unknown configuration fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(
        error
            .to_string()
            .contains("text search configuration \"no_such_config\" does not exist")
    );
    let error = client
        .simple_query("SELECT to_tsvector(999999::oid, 'x')")
        .expect_err("unknown configuration oid fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("text search configuration"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn custom_configuration_persists_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TEXT SEARCH DICTIONARY stored_dict (TEMPLATE = simple, STOPWORDS = english)",
    );
    run(
        &mut client,
        "CREATE TEXT SEARCH CONFIGURATION stored_cfg (PARSER = default)",
    );
    run(
        &mut client,
        "ALTER TEXT SEARCH CONFIGURATION stored_cfg ADD MAPPING FOR asciiword WITH stored_dict",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('stored_cfg', 'The Running')"
        )
        .as_deref(),
        Some("'running':2")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('stored_cfg', 'The Running')"
        )
        .as_deref(),
        Some("'running':2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT to_tsquery('stored_cfg', 'running')").as_deref(),
        Some("'running'")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT to_tsvector('stored_cfg', 'The Running') @@ to_tsquery('stored_cfg', 'running')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_ts_config WHERE cfgname = 'stored_cfg'"
        )
        .as_deref(),
        Some("1")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
