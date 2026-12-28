//! End-to-end tests for SQL/JSON constructors, `OVERLAPS`, `substring ...
//! SIMILAR ... ESCAPE`, `generate_series` overloads, multi-argument `unnest`
//! and named arguments.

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
            "rusty_server_sql_expr_gaps_{}_{}",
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
fn json_constructors_support_sql_json_syntax() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let object = run(
        &mut client,
        "SELECT JSON_OBJECT('a': 1, 'b': 'x')",
    );
    assert_eq!(object[0].columns[0].name, "json_object");
    assert_eq!(object[0].columns[0].type_oid, 114);
    assert_eq!(
        text(&object[0], 0, 0).as_deref(),
        Some(r#"{"a":1,"b":"x"}"#)
    );

    let single = run(&mut client, "SELECT JSON_OBJECT('a': 1)");
    assert_eq!(text(&single[0], 0, 0).as_deref(), Some(r#"{"a":1}"#));

    let empty = run(&mut client, "SELECT JSON_OBJECT()");
    assert_eq!(text(&empty[0], 0, 0).as_deref(), Some("{}"));

    let flat = run(&mut client, "SELECT JSON_OBJECT('a', 1, 'b', 'x')");
    assert_eq!(
        text(&flat[0], 0, 0).as_deref(),
        Some(r#"{"a":1,"b":"x"}"#)
    );

    let with_null = run(&mut client, "SELECT JSON_OBJECT('a': 1, 'b': NULL)");
    assert_eq!(
        text(&with_null[0], 0, 0).as_deref(),
        Some(r#"{"a":1,"b":null}"#)
    );

    let absent = run(
        &mut client,
        "SELECT JSON_OBJECT('a': 1, 'b': NULL ABSENT ON NULL)",
    );
    assert_eq!(text(&absent[0], 0, 0).as_deref(), Some(r#"{"a":1}"#));

    let duplicates = run(
        &mut client,
        "SELECT JSON_OBJECT('a': 1, 'a': 2 WITHOUT UNIQUE KEYS)",
    );
    assert_eq!(
        text(&duplicates[0], 0, 0).as_deref(),
        Some(r#"{"a":1,"a":2}"#)
    );

    let duplicate_error = client
        .simple_query("SELECT JSON_OBJECT('a': 1, 'a': 2)")
        .expect_err("duplicate keys are rejected by default");
    assert_eq!(duplicate_error.sqlstate(), Some("22023"));

    let array = run(&mut client, "SELECT JSON_ARRAY(1, 2, 3)");
    assert_eq!(array[0].columns[0].name, "json_array");
    assert_eq!(text(&array[0], 0, 0).as_deref(), Some("[1,2,3]"));

    let array_with_null = run(&mut client, "SELECT JSON_ARRAY(1, NULL, 2)");
    assert_eq!(
        text(&array_with_null[0], 0, 0).as_deref(),
        Some("[1,null,2]")
    );

    let array_absent = run(
        &mut client,
        "SELECT JSON_ARRAY(1, NULL, 2 ABSENT ON NULL)",
    );
    assert_eq!(text(&array_absent[0], 0, 0).as_deref(), Some("[1,2]"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_array_subquery_and_object_array_aggregates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE items (id int, label text)");
    run(
        &mut client,
        "INSERT INTO items VALUES (2, 'b'), (1, 'a')",
    );

    let subquery = run(
        &mut client,
        "SELECT JSON_ARRAY(SELECT id FROM items ORDER BY id)",
    );
    assert_eq!(subquery[0].columns[0].name, "json_array");
    assert_eq!(subquery[0].columns[0].type_oid, 114);
    assert_eq!(text(&subquery[0], 0, 0).as_deref(), Some("[1,2]"));

    let empty = run(
        &mut client,
        "SELECT JSON_ARRAY(SELECT id FROM items WHERE false)",
    );
    assert_eq!(text(&empty[0], 0, 0).as_deref(), Some("[]"));

    let subquery_nulls = run(
        &mut client,
        "SELECT JSON_ARRAY(SELECT NULL::int), JSON_ARRAY(SELECT NULL::int ABSENT ON NULL)",
    );
    assert_eq!(
        text(&subquery_nulls[0], 0, 0).as_deref(),
        Some("[null]")
    );
    assert_eq!(text(&subquery_nulls[0], 0, 1).as_deref(), Some("[]"));

    let object_agg = run(
        &mut client,
        "SELECT JSON_OBJECTAGG(label: id ORDER BY label) FROM items",
    );
    assert_eq!(object_agg[0].columns[0].name, "json_objectagg");
    assert_eq!(text(&object_agg[0], 0, 0).as_deref(), Some(r#"{"a":1,"b":2}"#));

    let object_agg_absent = run(
        &mut client,
        "SELECT JSON_OBJECTAGG(k: v ABSENT ON NULL) FROM (VALUES ('a', 1), ('b', NULL)) AS t(k, v)",
    );
    assert_eq!(
        text(&object_agg_absent[0], 0, 0).as_deref(),
        Some(r#"{"a":1}"#)
    );

    let array_agg = run(
        &mut client,
        "SELECT JSON_ARRAYAGG(x) FROM (VALUES (1), (2)) AS t(x)",
    );
    assert_eq!(array_agg[0].columns[0].name, "json_arrayagg");
    assert_eq!(text(&array_agg[0], 0, 0).as_deref(), Some("[1,2]"));

    let array_agg_null = run(
        &mut client,
        "SELECT JSON_ARRAYAGG(x) FROM (VALUES (1), (NULL), (2)) AS t(x)",
    );
    assert_eq!(
        text(&array_agg_null[0], 0, 0).as_deref(),
        Some("[1,null,2]")
    );

    let array_agg_absent = run(
        &mut client,
        "SELECT JSON_ARRAYAGG(x ABSENT ON NULL) FROM (VALUES (1), (NULL), (2)) AS t(x)",
    );
    assert_eq!(
        text(&array_agg_absent[0], 0, 0).as_deref(),
        Some("[1,2]")
    );

    let array_agg_ordered = run(
        &mut client,
        "SELECT JSON_ARRAYAGG(id ORDER BY id DESC) FROM items",
    );
    assert_eq!(text(&array_agg_ordered[0], 0, 0).as_deref(), Some("[2,1]"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn overlaps_uses_the_four_argument_function() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let touch = run(
        &mut client,
        "SELECT (date '2024-01-01', date '2024-01-02') OVERLAPS (date '2024-01-02', date '2024-01-03')",
    );
    assert_eq!(text(&touch[0], 0, 0).as_deref(), Some("f"));

    let overlap = run(
        &mut client,
        "SELECT (date '2024-01-01', date '2024-01-03') OVERLAPS (date '2024-01-02', date '2024-01-04')",
    );
    assert_eq!(text(&overlap[0], 0, 0).as_deref(), Some("t"));

    let reversed = run(
        &mut client,
        "SELECT (date '2024-01-04', date '2024-01-02') OVERLAPS (date '2024-01-01', date '2024-01-03')",
    );
    assert_eq!(text(&reversed[0], 0, 0).as_deref(), Some("t"));

    let timestamp_overlap = run(
        &mut client,
        "SELECT (timestamp '2024-01-01 00:00:00', timestamp '2024-01-01 12:00:00') OVERLAPS (timestamp '2024-01-01 06:00:00', timestamp '2024-01-01 18:00:00')",
    );
    assert_eq!(text(&timestamp_overlap[0], 0, 0).as_deref(), Some("t"));

    let timestamp_disjoint = run(
        &mut client,
        "SELECT (timestamp '2024-01-01 00:00:00', timestamp '2024-01-01 06:00:00') OVERLAPS (timestamp '2024-01-01 06:00:00', timestamp '2024-01-01 12:00:00')",
    );
    assert_eq!(text(&timestamp_disjoint[0], 0, 0).as_deref(), Some("f"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn substring_similar_escape_extracts_the_marked_span() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let marked = run(
        &mut client,
        "SELECT substring('Thomas' SIMILAR '%#\"o_a#\"_' ESCAPE '#')",
    );
    assert_eq!(text(&marked[0], 0, 0).as_deref(), Some("oma"));

    let marked_from_for = run(
        &mut client,
        "SELECT substring('Thomas' from '%#\"o_a#\"_' for '#')",
    );
    assert_eq!(text(&marked_from_for[0], 0, 0).as_deref(), Some("oma"));

    let whole = run(
        &mut client,
        "SELECT substring('Thomas' SIMILAR 'Thom%' ESCAPE '#')",
    );
    assert_eq!(text(&whole[0], 0, 0).as_deref(), Some("Thomas"));

    let no_match = run(
        &mut client,
        "SELECT substring('Thomas' SIMILAR 'Thom' ESCAPE '#')",
    );
    assert_eq!(text(&no_match[0], 0, 0), None);

    let literal_percent = run(
        &mut client,
        "SELECT substring('a%b' SIMILAR 'a#%b' ESCAPE '#')",
    );
    assert_eq!(text(&literal_percent[0], 0, 0).as_deref(), Some("a%b"));

    let ordinary = run(
        &mut client,
        "SELECT substring('Thomas' from 2 for 3), substring('Thomas', 2, 3)",
    );
    assert_eq!(text(&ordinary[0], 0, 0).as_deref(), Some("hom"));
    assert_eq!(text(&ordinary[0], 0, 1).as_deref(), Some("hom"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn make_interval_accepts_named_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let days = run(&mut client, "SELECT make_interval(days => 2)");
    assert_eq!(text(&days[0], 0, 0).as_deref(), Some("2 days"));

    let hours_days = run(
        &mut client,
        "SELECT make_interval(hours => 1, days => 2)",
    );
    assert_eq!(
        text(&hours_days[0], 0, 0).as_deref(),
        Some("2 days 01:00:00")
    );

    let years_months = run(
        &mut client,
        "SELECT make_interval(years := 1, months => 2)",
    );
    assert_eq!(
        text(&years_months[0], 0, 0).as_deref(),
        Some("1 year 2 mons")
    );

    let weeks_secs = run(
        &mut client,
        "SELECT make_interval(weeks => 1, secs => 1.5)",
    );
    assert_eq!(
        text(&weeks_secs[0], 0, 0).as_deref(),
        Some("7 days 00:00:01.5")
    );

    let positional = run(&mut client, "SELECT make_interval(1, 2)");
    assert_eq!(
        text(&positional[0], 0, 0).as_deref(),
        Some("1 year 2 mons")
    );

    let mixed = run(&mut client, "SELECT make_interval(1, days => 2)");
    assert_eq!(
        text(&mixed[0], 0, 0).as_deref(),
        Some("1 year 2 days")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generate_series_overloads_for_bigint_numeric_and_timestamps() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let bigint = run(
        &mut client,
        "SELECT * FROM generate_series(1::bigint, 3::bigint)",
    );
    assert_eq!(bigint[0].columns[0].name, "generate_series");
    assert_eq!(bigint[0].columns[0].type_oid, 20);
    assert_eq!(bigint[0].rows.len(), 3);
    for (index, expected) in ["1", "2", "3"].iter().enumerate() {
        assert_eq!(
            text(&bigint[0], index, 0).as_deref(),
            Some(*expected)
        );
    }

    let bigint_descending = run(
        &mut client,
        "SELECT * FROM generate_series(5::bigint, 1::bigint, -2::bigint)",
    );
    assert_eq!(bigint_descending[0].rows.len(), 3);
    for (index, expected) in ["5", "3", "1"].iter().enumerate() {
        assert_eq!(
            text(&bigint_descending[0], index, 0).as_deref(),
            Some(*expected)
        );
    }

    let zero_step = client
        .simple_query("SELECT * FROM generate_series(1::bigint, 3::bigint, 0::bigint)")
        .expect_err("zero step is rejected");
    assert_eq!(zero_step.sqlstate(), Some("22023"));
    assert!(
        zero_step.to_string().contains("step size cannot equal zero"),
        "unexpected error: {zero_step}"
    );

    let numeric = run(
        &mut client,
        "SELECT * FROM generate_series(1.0::numeric, 3.0::numeric, 1.0::numeric)",
    );
    assert_eq!(numeric[0].columns[0].type_oid, 1700);
    assert_eq!(numeric[0].rows.len(), 3);
    for (index, expected) in ["1.0", "2.0", "3.0"].iter().enumerate() {
        assert_eq!(text(&numeric[0], index, 0).as_deref(), Some(*expected));
    }

    let numeric_descending = run(
        &mut client,
        "SELECT * FROM generate_series(3.0::numeric, 1.0::numeric, -1.0::numeric)",
    );
    assert_eq!(numeric_descending[0].rows.len(), 3);
    for (index, expected) in ["3.0", "2.0", "1.0"].iter().enumerate() {
        assert_eq!(
            text(&numeric_descending[0], index, 0).as_deref(),
            Some(*expected)
        );
    }

    let timestamp = run(
        &mut client,
        "SELECT * FROM generate_series(timestamp '2024-01-01', timestamp '2024-01-03', interval '1 day')",
    );
    assert_eq!(timestamp[0].columns[0].type_oid, 1114);
    assert_eq!(timestamp[0].rows.len(), 3);
    for (index, expected) in [
        "2024-01-01 00:00:00",
        "2024-01-02 00:00:00",
        "2024-01-03 00:00:00",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            text(&timestamp[0], index, 0).as_deref(),
            Some(*expected)
        );
    }

    let timestamp_descending = run(
        &mut client,
        "SELECT * FROM generate_series(timestamp '2024-01-03', timestamp '2024-01-01', interval '-1 day')",
    );
    assert_eq!(timestamp_descending[0].rows.len(), 3);
    assert_eq!(
        text(&timestamp_descending[0], 0, 0).as_deref(),
        Some("2024-01-03 00:00:00")
    );
    assert_eq!(
        text(&timestamp_descending[0], 2, 0).as_deref(),
        Some("2024-01-01 00:00:00")
    );

    let timestamptz = run(
        &mut client,
        "SELECT * FROM generate_series(timestamp with time zone '2024-01-01 00:00:00+00', timestamp with time zone '2024-01-02 00:00:00+00', interval '12 hours')",
    );
    assert_eq!(timestamptz[0].columns[0].type_oid, 1184);
    assert_eq!(timestamptz[0].rows.len(), 3);
    for (index, expected) in [
        "2024-01-01 00:00:00+00",
        "2024-01-01 12:00:00+00",
        "2024-01-02 00:00:00+00",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            text(&timestamptz[0], index, 0).as_deref(),
            Some(*expected)
        );
    }

    let int4 = run(&mut client, "SELECT * FROM generate_series(1, 3)");
    assert_eq!(int4[0].columns[0].type_oid, 23);
    assert_eq!(int4[0].rows.len(), 3);

    let target_list = run(&mut client, "SELECT generate_series(1::bigint, 3::bigint)");
    assert_eq!(target_list[0].rows.len(), 3);
    assert_eq!(text(&target_list[0], 2, 0).as_deref(), Some("3"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn multi_argument_unnest_zips_arrays_and_pads_with_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let equal = run(
        &mut client,
        "SELECT * FROM unnest(ARRAY[1,2], ARRAY['a','b']) AS u(x, y)",
    );
    assert_eq!(equal[0].columns[0].name, "x");
    assert_eq!(equal[0].columns[1].name, "y");
    assert_eq!(equal[0].rows.len(), 2);
    assert_eq!(text(&equal[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&equal[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&equal[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&equal[0], 1, 1).as_deref(), Some("b"));

    let first_longer = run(
        &mut client,
        "SELECT * FROM unnest(ARRAY[1,2,3], ARRAY['a','b']) AS u(x, y)",
    );
    assert_eq!(first_longer[0].rows.len(), 3);
    assert_eq!(text(&first_longer[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&first_longer[0], 2, 1), None);

    let second_longer = run(
        &mut client,
        "SELECT * FROM unnest(ARRAY[1], ARRAY['a','b','c']) AS u(x, y)",
    );
    assert_eq!(second_longer[0].rows.len(), 3);
    assert_eq!(text(&second_longer[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&second_longer[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&second_longer[0], 1, 0), None);
    assert_eq!(text(&second_longer[0], 1, 1).as_deref(), Some("b"));
    assert_eq!(text(&second_longer[0], 2, 0), None);
    assert_eq!(text(&second_longer[0], 2, 1).as_deref(), Some("c"));

    let default_names = run(
        &mut client,
        "SELECT * FROM unnest(ARRAY[1,2], ARRAY['a','b'])",
    );
    assert_eq!(default_names[0].columns[0].name, "unnest");
    assert_eq!(default_names[0].columns[1].name, "unnest");

    let three_arguments = run(
        &mut client,
        "SELECT * FROM unnest(ARRAY[1,2], ARRAY['a','b'], ARRAY[true,false]) AS u(x, y, z)",
    );
    assert_eq!(three_arguments[0].rows.len(), 2);
    assert_eq!(text(&three_arguments[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&three_arguments[0], 1, 1).as_deref(), Some("b"));
    assert_eq!(text(&three_arguments[0], 1, 2).as_deref(), Some("f"));

    let ordinality = run(
        &mut client,
        "SELECT * FROM unnest(ARRAY[1,2], ARRAY['a','b']) WITH ORDINALITY AS u(x, y, ord)",
    );
    assert_eq!(ordinality[0].rows.len(), 2);
    assert_eq!(text(&ordinality[0], 1, 2).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
