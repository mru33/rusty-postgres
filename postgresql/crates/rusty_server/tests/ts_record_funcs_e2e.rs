//! End-to-end tests for text search and record helper functions.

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
    client
        .simple_query(sql)
        .unwrap_or_else(|error| panic!("query failed ({error}): {sql}"))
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

fn column(client: &mut Client, sql: &str) -> Vec<Option<String>> {
    let results = run(client, sql);
    if results.is_empty() {
        return Vec::new();
    }
    (0..results[0].rows.len())
        .map(|row| text(&results[0], row, 0))
        .collect()
}

fn composite_rows(client: &mut Client, sql: &str) -> Vec<Vec<Option<String>>> {
    column(client, sql)
        .into_iter()
        .map(|row| {
            rusty_types::composite::parse(&row.expect("non-null row"))
                .expect("valid composite row text")
        })
        .collect()
}

fn field(row: &[Option<String>], index: usize) -> Option<&str> {
    row.get(index).and_then(|value| value.as_deref())
}

#[test]
fn ts_match_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_vq('fat:1 cat:2'::tsvector, 'fat & cat'::tsquery)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_vq('fat:1 cat:2'::tsvector, 'fat & dog'::tsquery)"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_qv('cat'::tsquery, 'fat:1 cat:2'::tsvector)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_qv('dog'::tsquery, 'fat:1 cat:2'::tsvector)"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tt('fat cat', 'cat')").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tt('fat cat', 'dog')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tt('fat cat', 'fat | dog')").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tt('fat cat', 'fat & dog')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tt('fat cat', '')").as_deref(),
        Some("f")
    );
    let error = client
        .simple_query("SELECT ts_match_tt('fat cat', 'fat &')")
        .expect_err("invalid tsquery text fails");
    assert_eq!(error.sqlstate(), Some("42601"));
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tt('', 'cat')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tq('fat cat', 'fat & cat')").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tq('fat cat', 'fat & dog')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_match_tq('fat cat', '')").as_deref(),
        Some("f")
    );

    let error = client
        .simple_query("SELECT ts_match_tq('fat cat', 'fat &')")
        .expect_err("invalid tsquery text fails like a cast");
    assert_eq!(error.sqlstate(), Some("42601"));
    assert!(error.to_string().contains("tsquery"));

    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_vq(NULL::tsvector, 'fat'::tsquery)"
        ),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_vq('fat'::tsvector, NULL::tsquery)"
        ),
        None
    );
    assert_eq!(scalar(&mut client, "SELECT ts_match_tt(NULL, 'cat')"), None);
    assert_eq!(scalar(&mut client, "SELECT ts_match_tt('cat', NULL)"), None);
    assert_eq!(scalar(&mut client, "SELECT ts_match_tq(NULL, 'cat')"), None);
    assert_eq!(scalar(&mut client, "SELECT ts_match_tq('cat', NULL)"), None);
    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_match_qv(NULL::tsquery, 'cat'::tsvector)"
        ),
        None
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn ts_lexize_uses_builtin_and_ddl_dictionaries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('simple', 'Cats')").as_deref(),
        Some("{cats}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('simple', '')").as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('english_stem', 'stars')").as_deref(),
        Some("{star}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('english_stem', 'skies')").as_deref(),
        Some("{sky}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('english_stem', 'the')").as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT ts_lexize('simple'::regdictionary, 'Dog')"
        )
        .as_deref(),
        Some("{dog}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize(3765::oid, 'Dog')").as_deref(),
        Some("{dog}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('simple', NULL)"),
        None
    );
    assert_eq!(scalar(&mut client, "SELECT ts_lexize(NULL, 'Dog')"), None);

    let error = client
        .simple_query("SELECT ts_lexize('no_such_dictionary', 'x')")
        .expect_err("unknown dictionary fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("text search dictionary"));
    let error = client
        .simple_query("SELECT ts_lexize(999999::oid, 'x')")
        .expect_err("unknown dictionary oid fails");
    assert_eq!(error.sqlstate(), Some("42704"));

    run(
        &mut client,
        "CREATE TEXT SEARCH DICTIONARY mydict (TEMPLATE = simple, STOPWORDS = english)",
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('mydict', 'the')").as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('mydict', 'Running')").as_deref(),
        Some("{running}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('mydict', '')").as_deref(),
        Some("{}")
    );
    run(
        &mut client,
        "CREATE TEXT SEARCH DICTIONARY rejectdict (TEMPLATE = simple, ACCEPT = false)",
    );
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('rejectdict', 'word')"),
        None
    );

    run(&mut client, "DROP TEXT SEARCH DICTIONARY mydict");
    let error = client
        .simple_query("SELECT ts_lexize('mydict', 'word')")
        .expect_err("dropped dictionary is unknown");
    assert_eq!(error.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn ts_parse_token_type_and_debug() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let token_types = composite_rows(&mut client, "SELECT * FROM ts_token_type('default')");
    assert_eq!(token_types.len(), 23);
    assert_eq!(
        token_types[0],
        vec![
            Some("1".to_owned()),
            Some("asciiword".to_owned()),
            Some("Word, all ASCII".to_owned()),
        ]
    );
    assert_eq!(field(&token_types[11], 1), Some("blank"));
    assert_eq!(field(&token_types[22], 1), Some("entity"));
    assert_eq!(field(&token_types[22], 2), Some("XML entity"));
    let by_oid = composite_rows(&mut client, "SELECT * FROM ts_token_type(3722::oid)");
    assert_eq!(by_oid.len(), 23);

    let parsed = composite_rows(
        &mut client,
        "SELECT * FROM ts_parse('default', 'The fat cat 42 user@example.com')",
    );
    let tokens: Vec<(String, String)> = parsed
        .iter()
        .map(|row| {
            (
                field(row, 0).unwrap_or("").to_owned(),
                field(row, 1).unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        tokens,
        vec![
            ("1".to_owned(), "The".to_owned()),
            ("12".to_owned(), " ".to_owned()),
            ("1".to_owned(), "fat".to_owned()),
            ("12".to_owned(), " ".to_owned()),
            ("1".to_owned(), "cat".to_owned()),
            ("12".to_owned(), " ".to_owned()),
            ("22".to_owned(), "42".to_owned()),
            ("12".to_owned(), " ".to_owned()),
            ("4".to_owned(), "user@example.com".to_owned()),
        ]
    );
    let url_tokens = composite_rows(
        &mut client,
        "SELECT * FROM ts_parse('default', 'http://www.example.com/path?q=1')",
    );
    let kinds: Vec<Option<&str>> = url_tokens.iter().map(|row| field(row, 0)).collect();
    assert_eq!(kinds, vec![Some("14"), Some("5"), Some("6"), Some("18")]);
    assert_eq!(field(&url_tokens[1], 1), Some("www.example.com/path?q=1"));
    assert_eq!(field(&url_tokens[2], 1), Some("www.example.com"));
    assert_eq!(field(&url_tokens[3], 1), Some("/path?q=1"));
    let via_oid = composite_rows(&mut client, "SELECT * FROM ts_parse(3722::oid, 'one two')");
    assert_eq!(via_oid.len(), 3);

    let error = client
        .simple_query("SELECT * FROM ts_parse('no_such_parser', 'x')")
        .expect_err("unknown parser fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert_eq!(
        scalar(&mut client, "SELECT ts_parse('default', NULL)"),
        None
    );
    assert_eq!(scalar(&mut client, "SELECT ts_parse(NULL, 'x')"), None);
    assert_eq!(scalar(&mut client, "SELECT ts_token_type(NULL)"), None);

    let debug_rows = composite_rows(&mut client, "SELECT * FROM ts_debug('simple', 'a fat cat')");
    let words: Vec<(Option<String>, Option<String>, Option<String>)> = debug_rows
        .iter()
        .filter(|row| field(row, 2) != Some(" "))
        .map(|row| {
            (
                field(row, 0).map(str::to_owned),
                field(row, 4).map(str::to_owned),
                field(row, 5).map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(
        words,
        vec![
            (
                Some("asciiword".to_owned()),
                Some("simple".to_owned()),
                Some("{a}".to_owned())
            ),
            (
                Some("asciiword".to_owned()),
                Some("simple".to_owned()),
                Some("{fat}".to_owned())
            ),
            (
                Some("asciiword".to_owned()),
                Some("simple".to_owned()),
                Some("{cat}".to_owned())
            ),
        ]
    );
    let blank_row = debug_rows
        .iter()
        .find(|row| field(row, 0) == Some("blank"))
        .expect("blank token row");
    assert_eq!(field(blank_row, 3), Some("{}"));
    assert_eq!(field(blank_row, 4), None);
    assert_eq!(field(blank_row, 5), None);

    let english_rows = composite_rows(
        &mut client,
        "SELECT * FROM ts_debug('english', '<b>cats run</b>')",
    );
    let cat_row = english_rows
        .iter()
        .find(|row| field(row, 2) == Some("cats"))
        .expect("cats row");
    assert_eq!(field(cat_row, 0), Some("asciiword"));
    assert_eq!(field(cat_row, 3), Some("{english_stem}"));
    assert_eq!(field(cat_row, 4), Some("english_stem"));
    assert_eq!(field(cat_row, 5), Some("{cat}"));
    let tag_row = english_rows
        .iter()
        .find(|row| field(row, 2) == Some("<b>"))
        .expect("tag row");
    assert_eq!(field(tag_row, 0), Some("tag"));
    assert_eq!(field(tag_row, 3), Some("{}"));
    assert_eq!(field(tag_row, 4), None);
    assert_eq!(field(tag_row, 5), None);

    let default_rows = composite_rows(&mut client, "SELECT * FROM ts_debug('fat cat')");
    assert!(
        default_rows
            .iter()
            .any(|row| { field(row, 2) == Some("fat") && field(row, 5) == Some("{fat}") })
    );
    assert_eq!(scalar(&mut client, "SELECT ts_debug(NULL)"), None);
    assert_eq!(scalar(&mut client, "SELECT ts_debug(NULL, 'doc')"), None);
    let error = client
        .simple_query("SELECT * FROM ts_debug('no_such_config', 'x')")
        .expect_err("unknown configuration fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("text search configuration"));

    run(
        &mut client,
        "CREATE TEXT SEARCH DICTIONARY dbg_dict (TEMPLATE = simple)",
    );
    run(
        &mut client,
        "CREATE TEXT SEARCH CONFIGURATION dbg_cfg (PARSER = default)",
    );
    run(
        &mut client,
        "ALTER TEXT SEARCH CONFIGURATION dbg_cfg ADD MAPPING FOR asciiword WITH dbg_dict",
    );
    let custom = composite_rows(&mut client, "SELECT * FROM ts_debug('dbg_cfg', 'Hello')");
    let hello = custom
        .iter()
        .find(|row| field(row, 2) == Some("Hello"))
        .expect("Hello row");
    assert_eq!(field(hello, 3), Some("{dbg_dict}"));
    assert_eq!(field(hello, 4), Some("dbg_dict"));
    assert_eq!(field(hello, 5), Some("{hello}"));
    run(&mut client, "DROP TEXT SEARCH CONFIGURATION dbg_cfg");
    run(&mut client, "DROP TEXT SEARCH DICTIONARY dbg_dict");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn text_search_ddl_persists_across_restart() {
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
        scalar(&mut client, "SELECT ts_lexize('stored_dict', 'Running')").as_deref(),
        Some("{running}")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        scalar(&mut client, "SELECT ts_lexize('stored_dict', 'the')").as_deref(),
        Some("{}")
    );
    let rows = composite_rows(&mut client, "SELECT * FROM ts_debug('stored_cfg', 'Hello')");
    let hello = rows
        .iter()
        .find(|row| field(row, 2) == Some("Hello"))
        .expect("Hello row after restart");
    assert_eq!(field(hello, 3), Some("{stored_dict}"));
    assert_eq!(field(hello, 4), Some("stored_dict"));
    assert_eq!(field(hello, 5), Some("{hello}"));

    run(&mut client, "DROP TEXT SEARCH CONFIGURATION stored_cfg");
    run(&mut client, "DROP TEXT SEARCH DICTIONARY stored_dict");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn record_comparison_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (sql, expected) in [
        ("SELECT record_eq(ROW(1, 'a'), ROW(1, 'a'))", "t"),
        ("SELECT record_eq(ROW(1, 'a'), ROW(1, 'b'))", "f"),
        ("SELECT record_ne(ROW(1, 'a'), ROW(1, 'b'))", "t"),
        ("SELECT record_ne(ROW(1, 'a'), ROW(1, 'a'))", "f"),
        ("SELECT record_lt(ROW(1, 'a'), ROW(1, 'b'))", "t"),
        ("SELECT record_lt(ROW(1, 'b'), ROW(1, 'a'))", "f"),
        ("SELECT record_le(ROW(1, 'a'), ROW(1, 'a'))", "t"),
        ("SELECT record_gt(ROW(2, 'a'), ROW(1, 'z'))", "t"),
        ("SELECT record_ge(ROW(1, 'a'), ROW(1, 'a'))", "t"),
        ("SELECT record_eq(ROW(1, NULL), ROW(1, NULL))", "t"),
        ("SELECT record_eq(ROW(1, NULL), ROW(1, 2))", "f"),
        ("SELECT record_lt(ROW(1, 2), ROW(1, NULL))", "t"),
        ("SELECT record_gt(ROW(1, NULL), ROW(1, 2))", "t"),
        ("SELECT record_lt(ROW(1, NULL), ROW(1, 2))", "f"),
        ("SELECT record_eq(ROW(1, 'a'), ROW(1::bigint, 'a'))", "t"),
        ("SELECT record_smaller(ROW(1, 2), ROW(1, 3))", "(1,2)"),
        ("SELECT record_larger(ROW(1, 2), ROW(1, 3))", "(1,3)"),
        ("SELECT record_smaller(ROW(1, 2), ROW(1, 2))", "(1,2)"),
        ("SELECT record_larger(ROW(1, 2), ROW(1, 2))", "(1,2)"),
        ("SELECT btrecordcmp(ROW(1, 2), ROW(1, 3))", "-1"),
        ("SELECT btrecordcmp(ROW(2, 2), ROW(1, 3))", "1"),
        ("SELECT btrecordcmp(ROW(1, 2), ROW(1, 2))", "0"),
    ] {
        assert_eq!(scalar(&mut client, sql).as_deref(), Some(expected), "{sql}");
    }

    for (sql, expected) in [
        ("SELECT record_image_eq(ROW(1, 'a'), ROW(1, 'a'))", "t"),
        ("SELECT record_image_eq(ROW(1, 'a'), ROW(1, 'b'))", "f"),
        ("SELECT record_image_ne(ROW(1, 'a'), ROW(1, 'b'))", "t"),
        ("SELECT record_image_lt(ROW(1, 'a'), ROW(1, 'b'))", "t"),
        ("SELECT record_image_le(ROW(1, 'a'), ROW(1, 'a'))", "t"),
        ("SELECT record_image_gt(ROW(1, 'b'), ROW(1, 'a'))", "t"),
        ("SELECT record_image_ge(ROW(1, 'a'), ROW(1, 'a'))", "t"),
        ("SELECT record_image_lt(ROW('10'), ROW('2'))", "t"),
        ("SELECT record_image_lt(ROW(1, 2), ROW(1, NULL))", "t"),
        ("SELECT record_image_eq(ROW(1, NULL), ROW(1, NULL))", "t"),
        ("SELECT btrecordimagecmp(ROW(1, 2), ROW(1, 3))", "-1"),
    ] {
        assert_eq!(scalar(&mut client, sql).as_deref(), Some(expected), "{sql}");
    }

    run(&mut client, "CREATE TYPE rec_t AS (a int, b text)");
    run(&mut client, "CREATE TABLE rec_tbl (id int, r rec_t)");
    run(
        &mut client,
        "INSERT INTO rec_tbl VALUES (1, ROW(1, 'a')), (2, ROW(2, 'b')), (3, ROW(1, NULL))",
    );
    let eq_rows: Vec<Option<String>> = column(
        &mut client,
        "SELECT record_eq(r, ROW(1, 'a')) FROM rec_tbl ORDER BY id",
    );
    assert_eq!(
        eq_rows,
        vec![
            Some("t".to_owned()),
            Some("f".to_owned()),
            Some("f".to_owned()),
        ]
    );
    let lt_rows: Vec<Option<String>> = column(
        &mut client,
        "SELECT record_lt(r, ROW(1, 'z')) FROM rec_tbl ORDER BY id",
    );
    assert_eq!(
        lt_rows,
        vec![
            Some("t".to_owned()),
            Some("f".to_owned()),
            Some("f".to_owned()),
        ]
    );
    let gt_null_row: Vec<Option<String>> = column(
        &mut client,
        "SELECT record_gt(r, ROW(1, 'z')) FROM rec_tbl WHERE id = 3",
    );
    assert_eq!(gt_null_row, vec![Some("t".to_owned())]);
    assert_eq!(
        scalar(
            &mut client,
            "SELECT record_eq(r, r) FROM rec_tbl WHERE id = 3"
        )
        .as_deref(),
        Some("t")
    );

    assert_eq!(scalar(&mut client, "SELECT record_eq(NULL, ROW(1))"), None);
    assert_eq!(scalar(&mut client, "SELECT record_eq(ROW(1), NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT record_smaller(NULL, ROW(1))"),
        None
    );

    let error = client
        .simple_query("SELECT record_eq(ROW(1), ROW(1, 2))")
        .expect_err("different column counts fail");
    assert_eq!(error.sqlstate(), Some("42804"));
    assert!(
        error
            .to_string()
            .contains("cannot compare record types with different numbers of columns")
    );
    let error = client
        .simple_query("SELECT record_eq(ROW(1, 'a'), ROW(1, 2))")
        .expect_err("dissimilar column types fail");
    assert_eq!(error.sqlstate(), Some("42804"));
    assert!(
        error
            .to_string()
            .contains("cannot compare dissimilar column types")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn record_io_and_binary_transfer() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (sql, expected) in [
        ("SELECT record_out(ROW(1, 'a'))", "(1,a)"),
        ("SELECT record_out(ROW(1, 'a,b'))", "(1,\"a,b\")"),
        ("SELECT record_out(ROW(1, NULL))", "(1,)"),
        (
            "SELECT record_out(ROW(1, 'hello world'))",
            "(1,\"hello world\")",
        ),
        ("SELECT record_out(ROW())", "()"),
        ("SELECT record_in('(1,a)', 100)", "(1,a)"),
        ("SELECT record_in('(1,\"a,b\")', 100, -1)", "(1,\"a,b\")"),
        ("SELECT record_in('(1,)', 100, -1)", "(1,)"),
        (
            "SELECT record_out(record_in('(1,\"a b\")', 100, -1))",
            "(1,\"a b\")",
        ),
        ("SELECT record_out(ROW(1, 'x'))", "(1,x)"),
    ] {
        assert_eq!(scalar(&mut client, sql).as_deref(), Some(expected), "{sql}");
    }

    assert_eq!(scalar(&mut client, "SELECT record_out(NULL)"), None);
    assert_eq!(scalar(&mut client, "SELECT record_in(NULL, 100)",), None);
    assert_eq!(scalar(&mut client, "SELECT record_in('(1,a)', NULL)"), None);
    let error = client
        .simple_query("SELECT record_in('1,a', 100, -1)")
        .expect_err("malformed record literal fails");
    assert_eq!(error.sqlstate(), Some("22P02"));
    assert!(error.to_string().contains("malformed record literal"));
    let error = client
        .simple_query("SELECT record_in('(1,a)', 2249, -1)")
        .expect_err("anonymous record input fails");
    assert_eq!(error.sqlstate(), Some("0A000"));

    assert_eq!(
        scalar(&mut client, "SELECT record_send(ROW(1, 'a'))").as_deref(),
        Some("\\x00000002000000170000000400000001000000190000000161")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT record_recv(record_send(ROW(1, 'a')), 100, -1)"
        )
        .as_deref(),
        Some("(1,a)")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT record_recv(record_send(ROW(1, NULL)), 100, -1)"
        )
        .as_deref(),
        Some("(1,)")
    );
    assert_eq!(scalar(&mut client, "SELECT record_send(NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT record_recv(NULL, 100, -1)"),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT record_recv(record_send(ROW(1, 'a')), NULL, -1)"
        ),
        None
    );
    let error = client
        .simple_query("SELECT record_recv('\\x00000001'::bytea, 100, -1)")
        .expect_err("truncated record binary input fails");
    assert_eq!(error.sqlstate(), Some("22P02"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn hash_record_and_aclitem() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let record_hash =
        scalar(&mut client, "SELECT hash_record(ROW(1, 'a'))").expect("hash_record value");
    assert_eq!(
        scalar(&mut client, "SELECT hash_record(ROW(1, 'a'))").as_deref(),
        Some(record_hash.as_str())
    );
    assert_eq!(
        scalar(&mut client, "SELECT hash_record(ROW(1, NULL))") != Some(record_hash.clone()),
        true
    );
    let extended_zero = scalar(&mut client, "SELECT hash_record_extended(ROW(1, 'a'), 0)")
        .expect("hash_record_extended value");
    let extended_one = scalar(&mut client, "SELECT hash_record_extended(ROW(1, 'a'), 1)")
        .expect("hash_record_extended seeded value");
    let extended_zero_value: i64 = extended_zero.parse().expect("int8 hash");
    let record_hash_value: i64 = record_hash.parse().expect("int4 hash");
    assert_eq!(
        extended_zero_value as u32, record_hash_value as u32,
        "seed zero keeps the 32-bit hash in the low bits"
    );
    assert_ne!(extended_zero, extended_one);

    assert_eq!(
        scalar(&mut client, "SELECT hash_aclitem('10=r/10')").as_deref(),
        Some("22")
    );
    assert_eq!(
        scalar(&mut client, "SELECT hash_aclitem('10=arwdDxt/10')").as_deref(),
        Some("147")
    );
    assert_eq!(
        scalar(&mut client, "SELECT hash_aclitem('postgres=r/postgres')").as_deref(),
        Some("22")
    );
    assert_eq!(
        scalar(&mut client, "SELECT hash_aclitem_extended('10=r/10', 0)").as_deref(),
        Some("22")
    );
    let seeded = scalar(&mut client, "SELECT hash_aclitem_extended('10=r/10', 1)")
        .expect("seeded aclitem hash");
    assert_ne!(seeded, "22");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT hash_aclitem_extended('10=r/10', 1) = hash_aclitem_extended('10=r/10', 1)"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(scalar(&mut client, "SELECT hash_record(NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT hash_record_extended(ROW(1), NULL)"),
        None
    );
    assert_eq!(scalar(&mut client, "SELECT hash_aclitem(NULL)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT hash_aclitem_extended('10=r/10', NULL)"),
        None
    );
    let error = client
        .simple_query("SELECT hash_aclitem('not-an-acl')")
        .expect_err("malformed aclitem fails");
    assert_eq!(error.sqlstate(), Some("22P02"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
