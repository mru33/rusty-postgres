//! End-to-end tests for PL/pgSQL scalar functions evaluated per row with
//! column and expression arguments.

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
            "rusty_server_plpgsql_row_arguments_{}_{}",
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

fn column(result: &QueryResult, column: usize) -> Vec<Option<String>> {
    (0..result.rows.len())
        .map(|row| text(result, row, column))
        .collect()
}

fn assert_query_error(client: &mut Client, sql: &str, code: &str, message: &str) {
    let error = client
        .simple_query(sql)
        .expect_err("statement must be rejected");
    assert_eq!(error.sqlstate(), Some(code), "{sql}: {error}");
    assert!(
        error.to_string().contains(message),
        "{sql}: unexpected error: {error}"
    );
}

#[test]
fn plpgsql_function_selects_column_argument_per_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$",
    );
    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (3), (1), (-2), (2)");

    let results = run(&mut client, "SELECT p_add(id, 1) FROM t ORDER BY id");
    assert_eq!(
        column(&results[0], 0),
        vec![
            Some("-1".to_owned()),
            Some("2".to_owned()),
            Some("3".to_owned()),
            Some("4".to_owned())
        ]
    );
}

#[test]
fn plpgsql_function_with_null_inputs_strict_and_non_strict() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_strict(x int) RETURNS int LANGUAGE plpgsql STRICT AS $$ BEGIN RETURN x * 10; END $$; \
         CREATE FUNCTION p_lenient(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN IF x IS NULL THEN RETURN -1; END IF; RETURN x * 10; END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (NULL), (3);",
    );

    let results = run(
        &mut client,
        "SELECT id, p_strict(id), p_lenient(id) FROM t ORDER BY id NULLS FIRST",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![None, Some("1".to_owned()), Some("3".to_owned())]
    );
    assert_eq!(
        column(&results[0], 1),
        vec![None, Some("10".to_owned()), Some("30".to_owned())]
    );
    assert_eq!(
        column(&results[0], 2),
        vec![
            Some("-1".to_owned()),
            Some("10".to_owned()),
            Some("30".to_owned())
        ]
    );
}

#[test]
fn plpgsql_function_in_where_order_by_and_join_on() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_positive(x int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RETURN x > 0; END $$; \
         CREATE FUNCTION p_double(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x * 2; END $$; \
         CREATE FUNCTION p_eq(a int, b int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RETURN a = b; END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (-2), (-1), (0), (1), (2); \
         CREATE TABLE a (id int); \
         INSERT INTO a VALUES (1), (2), (3); \
         CREATE TABLE b (id int); \
         INSERT INTO b VALUES (1), (3);",
    );

    let results = run(&mut client, "SELECT id FROM t WHERE p_positive(id) ORDER BY id");
    assert_eq!(
        column(&results[0], 0),
        vec![Some("1".to_owned()), Some("2".to_owned())]
    );

    let results = run(&mut client, "SELECT id FROM t ORDER BY p_double(id) DESC");
    assert_eq!(
        column(&results[0], 0),
        vec![
            Some("2".to_owned()),
            Some("1".to_owned()),
            Some("0".to_owned()),
            Some("-1".to_owned()),
            Some("-2".to_owned())
        ]
    );

    let results = run(
        &mut client,
        "SELECT a.id FROM a JOIN b ON p_eq(a.id, b.id) ORDER BY a.id",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("1".to_owned()), Some("3".to_owned())]
    );
}

#[test]
fn plpgsql_function_in_group_by_aggregates_having_and_nested_expressions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$; \
         CREATE FUNCTION p_even(x int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RETURN x % 2 = 0; END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (2), (3), (4);",
    );

    let results = run(
        &mut client,
        "SELECT p_even(id), count(*), sum(p_add(id, 1)) FROM t GROUP BY p_even(id) ORDER BY p_even(id)",
    );
    assert_eq!(column(&results[0], 0), vec![Some("f".to_owned()), Some("t".to_owned())]);
    assert_eq!(column(&results[0], 1), vec![Some("2".to_owned()), Some("2".to_owned())]);
    assert_eq!(column(&results[0], 2), vec![Some("6".to_owned()), Some("8".to_owned())]);

    let results = run(
        &mut client,
        "SELECT p_even(id), sum(id) FROM t GROUP BY p_even(id) HAVING sum(p_add(id, 0)) > 5 ORDER BY p_even(id)",
    );
    assert_eq!(column(&results[0], 0), vec![Some("t".to_owned())]);
    assert_eq!(column(&results[0], 1), vec![Some("6".to_owned())]);

    let results = run(&mut client, "SELECT p_add(id, 1) * 2 FROM t WHERE id = 2");
    assert_eq!(column(&results[0], 0), vec![Some("6".to_owned())]);
}

#[test]
fn plpgsql_function_in_subquery_and_cte() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (2), (3);",
    );

    let results = run(
        &mut client,
        "SELECT p_add(id, 1) FROM (SELECT id FROM t WHERE id > 1) AS s ORDER BY id",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("3".to_owned()), Some("4".to_owned())]
    );

    let results = run(
        &mut client,
        "WITH c AS (SELECT p_add(id, 1) AS v FROM t) SELECT sum(v) FROM c",
    );
    assert_eq!(column(&results[0], 0), vec![Some("9".to_owned())]);
}

#[test]
fn plpgsql_function_in_update_delete_and_insert_select() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_double(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x * 2; END $$; \
         CREATE FUNCTION p_positive(x int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RETURN x > 0; END $$; \
         CREATE FUNCTION p_gt(a int, b int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RETURN a > b; END $$; \
         CREATE TABLE items (id int, v int); \
         INSERT INTO items VALUES (1, 5), (2, -1), (3, 3);",
    );

    run(
        &mut client,
        "UPDATE items SET v = p_double(v) WHERE p_positive(id)",
    );
    let results = run(&mut client, "SELECT id, v FROM items ORDER BY id");
    assert_eq!(
        column(&results[0], 1),
        vec![
            Some("10".to_owned()),
            Some("-2".to_owned()),
            Some("6".to_owned())
        ]
    );

    run(&mut client, "CREATE TABLE copy_items (id int, v int)");
    run(
        &mut client,
        "INSERT INTO copy_items SELECT id, p_double(v) FROM items",
    );
    let results = run(&mut client, "SELECT id, v FROM copy_items ORDER BY id");
    assert_eq!(
        column(&results[0], 1),
        vec![
            Some("20".to_owned()),
            Some("-4".to_owned()),
            Some("12".to_owned())
        ]
    );

    run(&mut client, "DELETE FROM items WHERE p_gt(id, 2)");
    let results = run(&mut client, "SELECT id, v FROM items ORDER BY id");
    assert_eq!(
        column(&results[0], 0),
        vec![Some("1".to_owned()), Some("2".to_owned())]
    );
    assert_eq!(
        column(&results[0], 1),
        vec![Some("10".to_owned()), Some("-2".to_owned())]
    );
}

#[test]
fn plpgsql_function_default_and_named_arguments_in_row_context() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_inc(a int, b int DEFAULT 10) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$; \
         CREATE FUNCTION p_sub(a int, b int DEFAULT 100) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a - b; END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (2);",
    );

    let results = run(&mut client, "SELECT p_inc(id) FROM t ORDER BY id");
    assert_eq!(
        column(&results[0], 0),
        vec![Some("11".to_owned()), Some("12".to_owned())]
    );

    let results = run(&mut client, "SELECT p_inc(id, 5) FROM t ORDER BY id");
    assert_eq!(
        column(&results[0], 0),
        vec![Some("6".to_owned()), Some("7".to_owned())]
    );

    let results = run(
        &mut client,
        "SELECT p_sub(b => id, a => 5) FROM t ORDER BY id",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("4".to_owned()), Some("3".to_owned())]
    );
}

#[test]
fn plpgsql_function_with_internal_select_and_insert_per_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE lookup (k int, label text); \
         INSERT INTO lookup VALUES (1, 'one'), (2, 'two'); \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (2), (1); \
         CREATE TABLE audit (n int); \
         CREATE FUNCTION p_label(p_k int) RETURNS text LANGUAGE plpgsql AS $$ \
           DECLARE out_label text; \
           BEGIN SELECT l.label INTO out_label FROM lookup l WHERE l.k = p_k; RETURN out_label; END $$; \
         CREATE FUNCTION p_record(p_k int) RETURNS int LANGUAGE plpgsql AS $$ \
           BEGIN INSERT INTO audit VALUES (p_k); RETURN p_k * 10; END $$;",
    );

    let results = run(
        &mut client,
        "SELECT id, p_label(id) FROM t ORDER BY id",
    );
    assert_eq!(
        column(&results[0], 1),
        vec![Some("one".to_owned()), Some("two".to_owned())]
    );

    let results = run(&mut client, "SELECT id, p_record(id) FROM t ORDER BY id");
    assert_eq!(
        column(&results[0], 1),
        vec![Some("10".to_owned()), Some("20".to_owned())]
    );
    let results = run(&mut client, "SELECT n FROM audit ORDER BY n");
    assert_eq!(
        column(&results[0], 0),
        vec![Some("1".to_owned()), Some("2".to_owned())]
    );
}

#[test]
fn plpgsql_security_definer_with_column_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE secret (id int, v int); \
         INSERT INTO secret VALUES (1, 10), (2, 20); \
         CREATE TABLE nums (n int); \
         INSERT INTO nums VALUES (1), (2); \
         GRANT SELECT ON nums TO app; \
         CREATE FUNCTION p_secret_sum(p_n int) RETURNS int LANGUAGE plpgsql SECURITY DEFINER AS $$ \
           DECLARE total int; BEGIN SELECT coalesce(sum(v), 0) INTO total FROM secret WHERE id <= p_n; RETURN total; END $$; \
         CREATE FUNCTION p_who(p_n int) RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$ \
           DECLARE who text; BEGIN SELECT current_user::text INTO who; RETURN who; END $$;",
    );

    run(&mut client, "SET ROLE app");
    let results = run(
        &mut client,
        "SELECT p_secret_sum(n), p_who(n) FROM nums ORDER BY n",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("10".to_owned()), Some("30".to_owned())]
    );
    assert_eq!(
        column(&results[0], 1),
        vec![Some("postgres".to_owned()), Some("postgres".to_owned())]
    );
    assert_query_error(
        &mut client,
        "SELECT v FROM secret WHERE id = 1",
        "42501",
        "permission denied for table secret",
    );
}

#[test]
fn plpgsql_function_privilege_denied_with_column_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE FUNCTION p_secret(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x + 1; END $$; \
         REVOKE EXECUTE ON FUNCTION p_secret(int) FROM PUBLIC; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1); \
         GRANT SELECT ON t TO app;",
    );

    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT p_secret(id) FROM t",
        "42501",
        "permission denied for function p_secret",
    );
}

#[test]
fn plpgsql_function_raise_exception_propagates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_fail(x int) RETURNS int LANGUAGE plpgsql AS $$ \
           BEGIN IF x = 2 THEN RAISE EXCEPTION 'bad id %', x USING ERRCODE = '22012'; END IF; RETURN x; END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (2), (3);",
    );

    assert_query_error(
        &mut client,
        "SELECT p_fail(id) FROM t ORDER BY id",
        "22012",
        "bad id 2",
    );
}

#[test]
fn plpgsql_function_recursion_guard_with_column_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_loop(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN p_loop(x + 1); END $$; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1);",
    );

    assert_query_error(
        &mut client,
        "SELECT p_loop(id) FROM t",
        "54001",
        "stack depth limit exceeded",
    );
}
