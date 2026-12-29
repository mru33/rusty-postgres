//! End-to-end tests for encoding conversion function names.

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
            "rusty_server_encconv_{}_{}",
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
fn all_encoding_conversion_names_are_callable_for_ascii() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let names = [
        "big5_to_euc_tw", "big5_to_mic", "big5_to_utf8", "euc_cn_to_mic", "euc_cn_to_utf8",
        "euc_jis_2004_to_shift_jis_2004", "euc_jis_2004_to_utf8", "euc_jp_to_mic", "euc_jp_to_sjis",
        "euc_jp_to_utf8", "euc_kr_to_mic", "euc_kr_to_utf8", "euc_tw_to_big5", "euc_tw_to_mic",
        "euc_tw_to_utf8", "gb18030_to_utf8", "gbk_to_utf8", "iso8859_to_utf8", "iso_to_mic",
        "iso_to_win866", "johab_to_utf8", "koi8r_to_mic", "koi8r_to_win866", "latin1_to_mic",
        "latin2_to_mic", "latin3_to_mic", "latin4_to_mic", "mic_to_big5", "mic_to_euc_cn",
        "mic_to_euc_jp", "mic_to_euc_kr", "mic_to_euc_tw", "mic_to_iso", "mic_to_koi8r",
        "mic_to_latin1", "mic_to_latin2", "mic_to_latin3", "mic_to_latin4", "mic_to_sjis",
        "mic_to_win1250", "mic_to_win1251", "mic_to_win866", "shift_jis_2004_to_euc_jis_2004",
        "shift_jis_2004_to_utf8", "sjis_to_euc_jp", "sjis_to_mic", "sjis_to_utf8", "uhc_to_utf8",
        "utf8_to_big5", "utf8_to_euc_cn", "utf8_to_euc_jis_2004", "utf8_to_euc_jp", "utf8_to_euc_kr",
        "utf8_to_euc_tw", "utf8_to_gb18030", "utf8_to_gbk", "utf8_to_iso8859", "utf8_to_johab",
        "utf8_to_shift_jis_2004", "utf8_to_sjis", "utf8_to_uhc", "win1250_to_mic", "win1251_to_mic",
        "win1251_to_win866", "win866_to_iso", "win866_to_koi8r", "win866_to_mic", "win866_to_win1251",
    ];

    for name in names {
        let sql = format!("SELECT {name}('hello') AS v");
        let results = run(&mut client, &sql);
        assert_eq!(text(&results[0], 0, 0).as_deref(), Some("hello"), "{name}");
    }
}

fn assert_roundtrip(client: &mut Client, s: &str, enc: &str) {
    let sql = format!("SELECT convert_from(convert_to('{s}', '{enc}'), '{enc}')");
    let r = client.simple_query(&sql).unwrap_or_else(|e| panic!("{enc} roundtrip for {s:?} failed: {e:?}"));
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some(s), "{enc}");
}

#[test]
fn utf8_multibyte_round_trips_and_values() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_roundtrip(&mut client, "A", "EUC_JP");
    assert_roundtrip(&mut client, "A", "SJIS");
    assert_roundtrip(&mut client, "A", "EUC_KR");
    assert_roundtrip(&mut client, "A", "UHC");
    assert_roundtrip(&mut client, "A", "JOHAB");
    assert_roundtrip(&mut client, "A", "EUC_CN");
    assert_roundtrip(&mut client, "A", "GBK");
    assert_roundtrip(&mut client, "A", "GB18030");
    assert_roundtrip(&mut client, "A", "BIG5");
    assert_roundtrip(&mut client, "A", "EUC_TW");
    assert_roundtrip(&mut client, "A", "SHIFT_JIS_2004");
    assert_roundtrip(&mut client, "A", "EUC_JIS_2004");

    assert_roundtrip(&mut client, "あ", "EUC_JP");
    assert_roundtrip(&mut client, "あ", "SJIS");
    assert_roundtrip(&mut client, "가", "EUC_KR");
    assert_roundtrip(&mut client, "가", "UHC");
    assert_roundtrip(&mut client, "가", "JOHAB");
    assert_roundtrip(&mut client, "中", "EUC_CN");
    assert_roundtrip(&mut client, "中", "GBK");
    assert_roundtrip(&mut client, "中", "GB18030");
    assert_roundtrip(&mut client, "中", "BIG5");
    assert_roundtrip(&mut client, "あ", "SHIFT_JIS_2004");
    assert_roundtrip(&mut client, "あ", "EUC_JIS_2004");
}

#[test]
fn single_byte_and_mic_conversions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // latin1 / iso8859_to_utf8 alias
    let r = run(&mut client, "SELECT iso8859_to_utf8('hello')");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("hello"));
    let r = run(&mut client, "SELECT utf8_to_iso8859('hello')");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("hello"));

    // win866 round trips via convert
    let r = run(&mut client, "SELECT convert_from(convert_to('Привет', 'WIN866'), 'WIN866')");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("Привет"));

    // cyrillic MIC conversions (ASCII)
    let r = run(&mut client, "SELECT mic_to_koi8r(koi8r_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT mic_to_win1251(win1251_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT mic_to_iso(iso_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT mic_to_win866(win866_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));

    // latin mic
    let r = run(&mut client, "SELECT mic_to_latin1(latin1_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT mic_to_latin2(latin2_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT mic_to_latin3(latin3_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT mic_to_latin4(latin4_to_mic('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));

    // cross cyrillic
    let r = run(&mut client, "SELECT win866_to_koi8r(koi8r_to_win866('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT win866_to_win1251(win1251_to_win866('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
    let r = run(&mut client, "SELECT win866_to_iso(iso_to_win866('test'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("test"));
}

#[test]
fn invalid_sequences_are_reported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // invalid UTF8 in convert()
    let err = client
        .simple_query("SELECT convert('\\xff'::bytea, 'UTF8', 'LATIN1')")
        .expect_err("invalid utf8 should fail");
    let code = err.sqlstate().unwrap().to_string();
    assert!(code.starts_with("22"), "unexpected sqlstate: {code}");

    // invalid EUC_JP sequence
    let err = client
        .simple_query("SELECT convert('\\x81'::bytea, 'EUC_JP', 'UTF8')")
        .expect_err("invalid euc_jp should fail");
    let code = err.sqlstate().unwrap().to_string();
    assert!(code.starts_with("22"), "unexpected sqlstate: {code}");
}
