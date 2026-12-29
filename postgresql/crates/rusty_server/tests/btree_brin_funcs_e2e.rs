//! End-to-end tests for B-tree comparison and BRIN minmax-multi distance
//! functions.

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

fn check_cases(client: &mut Client, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(scalar(client, sql).as_deref(), Some(*expected), "{sql}");
    }
}

#[test]
fn btree_comparison_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    check_cases(
        &mut client,
        &[
            // Integer and cross-width integer comparisons.
            ("SELECT btint2cmp(1::int2, 2::int2)", "-1"),
            ("SELECT btint2cmp(2::int2, 2::int2)", "0"),
            ("SELECT btint2cmp(3::int2, 2::int2)", "1"),
            ("SELECT btint4cmp(100, 200)", "-1"),
            ("SELECT btint4cmp(100, 100)", "0"),
            ("SELECT btint4cmp(300, 200)", "1"),
            (
                "SELECT btint8cmp(10000000000::int8, 20000000000::int8)",
                "-1",
            ),
            (
                "SELECT btint8cmp(10000000000::int8, 10000000000::int8)",
                "0",
            ),
            (
                "SELECT btint8cmp(20000000000::int8, 10000000000::int8)",
                "1",
            ),
            ("SELECT btint24cmp(1::int2, 2)", "-1"),
            ("SELECT btint24cmp(2::int2, 2)", "0"),
            ("SELECT btint24cmp(3::int2, 2)", "1"),
            ("SELECT btint42cmp(1, 2::int2)", "-1"),
            ("SELECT btint42cmp(2, 2::int2)", "0"),
            ("SELECT btint42cmp(3, 2::int2)", "1"),
            ("SELECT btint28cmp(1::int2, 2::int8)", "-1"),
            ("SELECT btint28cmp(2::int2, 2::int8)", "0"),
            ("SELECT btint28cmp(3::int2, 2::int8)", "1"),
            ("SELECT btint82cmp(1::int8, 2::int2)", "-1"),
            ("SELECT btint82cmp(2::int8, 2::int2)", "0"),
            ("SELECT btint82cmp(3::int8, 2::int2)", "1"),
            ("SELECT btint48cmp(1, 2::int8)", "-1"),
            ("SELECT btint48cmp(2, 2::int8)", "0"),
            ("SELECT btint48cmp(3, 2::int8)", "1"),
            ("SELECT btint84cmp(1::int8, 2)", "-1"),
            ("SELECT btint84cmp(2::int8, 2)", "0"),
            ("SELECT btint84cmp(3::int8, 2)", "1"),
            // Float comparisons, including mixed precision and NaN ordering.
            ("SELECT btfloat4cmp(1.5::float4, 2.5::float4)", "-1"),
            ("SELECT btfloat4cmp(2.5::float4, 2.5::float4)", "0"),
            ("SELECT btfloat4cmp(3.5::float4, 2.5::float4)", "1"),
            ("SELECT btfloat8cmp(1.5::float8, 2.5::float8)", "-1"),
            ("SELECT btfloat8cmp(2.5::float8, 2.5::float8)", "0"),
            ("SELECT btfloat8cmp(3.5::float8, 2.5::float8)", "1"),
            ("SELECT btfloat48cmp(1.5::float4, 2.5::float8)", "-1"),
            ("SELECT btfloat48cmp(2.5::float4, 2.5::float8)", "0"),
            ("SELECT btfloat48cmp(3.5::float4, 2.5::float8)", "1"),
            ("SELECT btfloat84cmp(1.5::float8, 2.5::float4)", "-1"),
            ("SELECT btfloat84cmp(2.5::float8, 2.5::float4)", "0"),
            ("SELECT btfloat84cmp(3.5::float8, 2.5::float4)", "1"),
            ("SELECT btfloat4cmp('NaN'::float4, 1::float4)", "1"),
            ("SELECT btfloat4cmp(1::float4, 'NaN'::float4)", "-1"),
            ("SELECT btfloat4cmp('NaN'::float4, 'NaN'::float4)", "0"),
            ("SELECT btfloat8cmp('Infinity'::float8, 1::float8)", "1"),
            (
                "SELECT btfloat8cmp('-Infinity'::float8, 'Infinity'::float8)",
                "-1",
            ),
            ("SELECT btfloat8cmp('-0'::float8, '0'::float8)", "0"),
            ("SELECT btfloat48cmp('NaN'::float4, 'NaN'::float8)", "0"),
            // Boolean and OID comparisons.
            ("SELECT btboolcmp(false, true)", "-1"),
            ("SELECT btboolcmp(true, true)", "0"),
            ("SELECT btboolcmp(true, false)", "1"),
            ("SELECT btoidcmp(1::oid, 2::oid)", "-1"),
            ("SELECT btoidcmp(2::oid, 2::oid)", "0"),
            ("SELECT btoidcmp(3::oid, 2::oid)", "1"),
            // Text, name and bpchar comparisons.
            ("SELECT bttextcmp('a', 'c')", "-1"),
            ("SELECT bttextcmp('a', 'a')", "0"),
            ("SELECT bttextcmp('c', 'a')", "1"),
            ("SELECT bttextcmp('B', 'a')", "-1"),
            ("SELECT bttextcmp('a', 'B')", "1"),
            ("SELECT bttextcmp('abc', 'ab')", "1"),
            ("SELECT btnamecmp('a'::name, 'c'::name)", "-1"),
            ("SELECT btnamecmp('a'::name, 'a'::name)", "0"),
            ("SELECT btnamecmp('c'::name, 'a'::name)", "1"),
            ("SELECT btnametextcmp('a'::name, 'c')", "-1"),
            ("SELECT btnametextcmp('a'::name, 'a')", "0"),
            ("SELECT btnametextcmp('c'::name, 'a')", "1"),
            ("SELECT bttextnamecmp('a', 'c'::name)", "-1"),
            ("SELECT bttextnamecmp('a', 'a'::name)", "0"),
            ("SELECT bttextnamecmp('c', 'a'::name)", "1"),
            (
                "SELECT btbpchar_pattern_cmp('a'::bpchar, 'c'::bpchar)",
                "-1",
            ),
            (
                "SELECT btbpchar_pattern_cmp('a   '::bpchar, 'a'::bpchar)",
                "0",
            ),
            (
                "SELECT btbpchar_pattern_cmp('ab'::bpchar, 'a'::bpchar)",
                "1",
            ),
            ("SELECT btcharcmp(charin('a'), charin('c'))", "-1"),
            ("SELECT btcharcmp(charin('a'), charin('a'))", "0"),
            ("SELECT btcharcmp(charin('c'), charin('a'))", "1"),
            // TID, oidvector and array comparisons.
            ("SELECT bttidcmp(tidin('(0,1)'), tidin('(0,2)'))", "-1"),
            ("SELECT bttidcmp(tidin('(0,1)'), tidin('(0,1)'))", "0"),
            ("SELECT bttidcmp(tidin('(1,0)'), tidin('(0,100)'))", "1"),
            (
                "SELECT btoidvectorcmp(oidvectorin('1 2'), oidvectorin('1 3'))",
                "-1",
            ),
            (
                "SELECT btoidvectorcmp(oidvectorin('1 2'), oidvectorin('1 2'))",
                "0",
            ),
            (
                "SELECT btoidvectorcmp(oidvectorin('1 3'), oidvectorin('1 2'))",
                "1",
            ),
            (
                "SELECT btoidvectorcmp(oidvectorin('1 2'), oidvectorin('1 2 3'))",
                "-1",
            ),
            (
                "SELECT btoidvectorcmp(oidvectorin('1 2 3'), oidvectorin('1 2'))",
                "1",
            ),
            ("SELECT btarraycmp(ARRAY[1,2], ARRAY[1,3])", "-1"),
            ("SELECT btarraycmp(ARRAY[1,2], ARRAY[1,2])", "0"),
            ("SELECT btarraycmp(ARRAY[2,2], ARRAY[1,3])", "1"),
            ("SELECT btarraycmp(ARRAY[1,NULL], ARRAY[1,2])", "1"),
            (
                "SELECT btarraycmp(string_to_array('', ','), ARRAY[1])",
                "-1",
            ),
            (
                "SELECT btarraycmp(string_to_array('', ','), string_to_array('', ','))",
                "0",
            ),
            ("SELECT btarraycmp(ARRAY['a','c'], ARRAY['a','b'])", "1"),
        ],
    );

    // Strict functions return NULL for NULL arguments.
    check_cases(
        &mut client,
        &[
            ("SELECT btint4cmp(NULL::int4, 1) IS NULL", "t"),
            ("SELECT bttextcmp(NULL, 'a') IS NULL", "t"),
        ],
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn btree_equalimage_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    check_cases(
        &mut client,
        &[
            ("SELECT btequalimage(23::oid)", "t"),
            ("SELECT btequalimage(25::oid)", "t"),
            ("SELECT btequalimage(1043::oid)", "t"),
            ("SELECT btequalimage(0::oid)", "t"),
            ("SELECT btvarstrequalimage(25::oid)", "t"),
            ("SELECT btvarstrequalimage(1042::oid)", "t"),
            ("SELECT btvarstrequalimage(0::oid)", "t"),
            ("SELECT btequalimage(NULL::oid) IS NULL", "t"),
            ("SELECT btvarstrequalimage(NULL::oid) IS NULL", "t"),
        ],
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn brin_minmax_multi_distance_numeric_and_temporal() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    check_cases(
        &mut client,
        &[
            // Integer distances.
            (
                "SELECT brin_minmax_multi_distance_int2(1::int2, 4::int2)",
                "3",
            ),
            (
                "SELECT brin_minmax_multi_distance_int2(4::int2, 4::int2)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_int2(5::int2, 2::int2)",
                "-3",
            ),
            ("SELECT brin_minmax_multi_distance_int4(10, 25)", "15"),
            ("SELECT brin_minmax_multi_distance_int4(25, 25)", "0"),
            ("SELECT brin_minmax_multi_distance_int4(25, 2)", "-23"),
            (
                "SELECT brin_minmax_multi_distance_int8(10000000000::int8, 10000000005::int8)",
                "5",
            ),
            (
                "SELECT brin_minmax_multi_distance_int8(10000000005::int8, 10000000005::int8)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_int8(10000000000::int8, 9999999995::int8)",
                "-5",
            ),
            // Floating-point distances, including NaN.
            (
                "SELECT brin_minmax_multi_distance_float4(1.5::float4, 3.5::float4)",
                "2",
            ),
            (
                "SELECT brin_minmax_multi_distance_float4(3.5::float4, 3.5::float4)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_float4('NaN'::float4, 'NaN'::float4)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_float4('NaN'::float4, 1::float4)",
                "Infinity",
            ),
            (
                "SELECT brin_minmax_multi_distance_float4(1::float4, 'NaN'::float4)",
                "Infinity",
            ),
            (
                "SELECT brin_minmax_multi_distance_float8(1.5::float8, 4::float8)",
                "2.5",
            ),
            (
                "SELECT brin_minmax_multi_distance_float8(4::float8, 4::float8)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_float8(1::float8, 2::float8) - brin_minmax_multi_distance_float8(2::float8, 1::float8)",
                "2",
            ),
            (
                "SELECT brin_minmax_multi_distance_float8('NaN'::float8, 'NaN'::float8)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_float8('NaN'::float8, 1::float8)",
                "Infinity",
            ),
            (
                "SELECT brin_minmax_multi_distance_float8(1::float8, 'NaN'::float8)",
                "Infinity",
            ),
            // Numeric distances.
            (
                "SELECT brin_minmax_multi_distance_numeric(1.5::numeric, 4.25::numeric)",
                "2.75",
            ),
            (
                "SELECT brin_minmax_multi_distance_numeric(4.25::numeric, 4.25::numeric)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_numeric(4.25::numeric, 1.5::numeric)",
                "-2.75",
            ),
            (
                "SELECT brin_minmax_multi_distance_numeric('NaN'::numeric, 'NaN'::numeric)",
                "NaN",
            ),
            // TID distances use block * 291 + offset.
            (
                "SELECT brin_minmax_multi_distance_tid(tidin('(0,1)'), tidin('(0,5)'))",
                "4",
            ),
            (
                "SELECT brin_minmax_multi_distance_tid(tidin('(1,0)'), tidin('(1,0)'))",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_tid(tidin('(0,1)'), tidin('(1,0)'))",
                "290",
            ),
            (
                "SELECT brin_minmax_multi_distance_tid(tidin('(1,0)'), tidin('(0,1)'))",
                "-290",
            ),
            (
                "SELECT brin_minmax_multi_distance_tid(tidin('(0,5)'), tidin('(0,1)'))",
                "-4",
            ),
            // UUID distances use a base-256 fractional fold from the last byte.
            (
                "SELECT brin_minmax_multi_distance_uuid('00000000-0000-0000-0000-000000000000'::uuid, '01000000-0000-0000-0000-000000000000'::uuid)",
                "0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_uuid('01000000-0000-0000-0000-000000000000'::uuid, '01000000-0000-0000-0000-000000000000'::uuid)",
                "0",
            ),
            // Date, time, timestamp, timetz and interval distances.
            (
                "SELECT brin_minmax_multi_distance_date('2024-01-01'::date, '2024-01-11'::date)",
                "10",
            ),
            (
                "SELECT brin_minmax_multi_distance_date('2024-01-11'::date, '2024-01-11'::date)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_date('2024-01-11'::date, '2024-01-01'::date)",
                "-10",
            ),
            (
                "SELECT brin_minmax_multi_distance_time('01:00:00'::time, '02:30:00'::time)",
                "5400000000",
            ),
            (
                "SELECT brin_minmax_multi_distance_time('02:30:00'::time, '02:30:00'::time)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_time('02:30:00'::time, '01:00:00'::time)",
                "-5400000000",
            ),
            (
                "SELECT brin_minmax_multi_distance_timestamp('2024-01-01 00:00:00'::timestamp, '2024-01-02 00:00:00'::timestamp)",
                "86400000000",
            ),
            (
                "SELECT brin_minmax_multi_distance_timestamp('2024-01-02 00:00:00'::timestamp, '2024-01-02 00:00:00'::timestamp)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_timestamp('2024-01-02 00:00:00'::timestamp, '2024-01-01 00:00:00'::timestamp)",
                "-86400000000",
            ),
            (
                "SELECT brin_minmax_multi_distance_timetz('01:00:00+00'::timetz, '02:00:00+00'::timetz)",
                "3600000000",
            ),
            (
                "SELECT brin_minmax_multi_distance_timetz('01:00:00+00'::timetz, '02:00:00+01'::timetz)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_timetz('01:00:00+00'::timetz, '03:00:00+01'::timetz)",
                "3600000000",
            ),
            (
                "SELECT brin_minmax_multi_distance_interval('1 day'::interval, '3 days'::interval)",
                "2",
            ),
            (
                "SELECT brin_minmax_multi_distance_interval('1 day'::interval, '2 days 12:00:00'::interval)",
                "1.5",
            ),
            (
                "SELECT brin_minmax_multi_distance_interval('1 day'::interval, '1 month 1 day'::interval)",
                "30",
            ),
            (
                "SELECT brin_minmax_multi_distance_interval('2 days'::interval, '2 days'::interval)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_interval('2 days'::interval, '1 day'::interval)",
                "-1",
            ),
            // NULL arguments are strict.
            (
                "SELECT brin_minmax_multi_distance_int4(NULL::int4, 1) IS NULL",
                "t",
            ),
            (
                "SELECT brin_minmax_multi_distance_date(NULL::date, '2024-01-01'::date) IS NULL",
                "t",
            ),
        ],
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn brin_minmax_multi_distance_network_and_lsn() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    check_cases(
        &mut client,
        &[
            (
                "SELECT brin_minmax_multi_distance_pg_lsn('0/100'::pg_lsn, '0/200'::pg_lsn)",
                "256",
            ),
            (
                "SELECT brin_minmax_multi_distance_pg_lsn('0/200'::pg_lsn, '0/200'::pg_lsn)",
                "0",
            ),
            // XLogRecPtr subtraction is unsigned, so a reversed pair wraps
            // exactly as PostgreSQL's implementation does.
            (
                "SELECT brin_minmax_multi_distance_pg_lsn('0/200'::pg_lsn, '0/100'::pg_lsn)",
                "18446744073709552000",
            ),
            (
                "SELECT brin_minmax_multi_distance_pg_lsn('0/FFFFFFFF'::pg_lsn, '1/0'::pg_lsn)",
                "1",
            ),
            (
                "SELECT brin_minmax_multi_distance_macaddr('00:00:00:00:00:00'::macaddr, '01:00:00:00:00:00'::macaddr)",
                "0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_macaddr('01:00:00:00:00:00'::macaddr, '01:00:00:00:00:00'::macaddr)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_macaddr('01:00:00:00:00:00'::macaddr, '00:00:00:00:00:00'::macaddr)",
                "-0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_macaddr8('00:00:00:00:00:00:00:00'::macaddr8, '01:00:00:00:00:00:00:00'::macaddr8)",
                "0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_macaddr8('01:00:00:00:00:00:00:00'::macaddr8, '01:00:00:00:00:00:00:00'::macaddr8)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_macaddr8('01:00:00:00:00:00:00:00'::macaddr8, '00:00:00:00:00:00:00:00'::macaddr8)",
                "-0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('10.0.0.0/8'::inet, '11.0.0.0/8'::inet)",
                "0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('10.0.0.0/8'::inet, '10.0.0.0/8'::inet)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('11.0.0.0/8'::inet, '10.0.0.0/8'::inet)",
                "-0.00390625",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('192.168.1.100/24'::inet, '192.168.1.100/24'::inet)",
                "0",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('192.168.1.1'::inet, '::1'::inet)",
                "1",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('::1'::inet, '192.168.1.1'::inet)",
                "1",
            ),
            (
                "SELECT brin_minmax_multi_distance_inet('2001:db8::/32'::inet, '2001:db8::/32'::inet)",
                "0",
            ),
        ],
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
