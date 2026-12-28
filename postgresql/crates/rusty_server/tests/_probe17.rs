use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use rusty_client::{Client, ClientOptions, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
struct Cluster { directory: PathBuf }
impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!("rusty_probe17_{}_{}", std::process::id(), id));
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
    fn path(&self) -> &Path { &self.directory }
}
impl Drop for Cluster { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.directory); } }
fn start_server(cluster: &Cluster) -> ServerHandle {
    let mut config = Config::new();
    config.set("port", "0").unwrap();
    config.set("listen_addresses", "127.0.0.1").unwrap();
    config.set("unix_socket_directories", "").unwrap();
    config.set("data_directory", cluster.path().to_str().unwrap()).unwrap();
    config.set("log_statement", "none").unwrap();
    Server::start(config).unwrap()
}
fn connect(handle: &ServerHandle) -> Client {
    let port = handle.local_addr().unwrap().port();
    let options = ClientOptions::new("postgres").with_host("127.0.0.1").with_port(port).with_database("postgres").with_sslmode(SslMode::Disable);
    Client::connect(options).unwrap()
}
#[test]
fn probe_features() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let statements = [
        "CREATE TABLE t (a int, b int)",
        "INSERT INTO t VALUES (1,1),(2,2)",
        "UPDATE t SET (a, b) = (10, 20) WHERE a = 1",
        "SELECT * FROM t ORDER BY a",
        "SELECT * FROM t ORDER BY 1 DESC",
        "SELECT a, count(*) FROM t GROUP BY 1 ORDER BY 1",
        "SELECT * FROM t WHERE a::text = '10'",
        "EXPLAIN (FORMAT JSON) SELECT 1",
        "SELECT 1 AS one",
        "WITH c AS (SELECT 1 AS a) INSERT INTO t SELECT a, a FROM c RETURNING *",
        "INSERT INTO t SELECT 5, 5 UNION ALL SELECT 6, 6 RETURNING a",
        "UPDATE t SET a = a + 1 RETURNING OLD.a, NEW.a",
        "DELETE FROM t WHERE a = 6 RETURNING OLD.a",
        "INSERT INTO t VALUES (7, 7) RETURNING OLD.*, NEW.*",
        "SELECT * FROM t FOR UPDATE OF t",
        "SELECT * FROM t FOR SHARE",
        "SELECT * FROM t FOR KEY SHARE",
        "SELECT * FROM t FOR NO KEY UPDATE",
        "DECLARE c SCROLL CURSOR FOR SELECT a FROM t ORDER BY a",
        "FETCH 1 FROM c",
        "FETCH PRIOR FROM c",
        "MOVE FORWARD ALL IN c",
        "FETCH BACKWARD 1 FROM c",
        "CLOSE c",
        "SELECT * FROM generate_series(1,3) AS g(x) WHERE x % 2 = 1",
        "SELECT sum(x) FILTER (WHERE x % 2 = 1) FROM generate_series(1,5) AS g(x)",
        "SELECT array_agg(x ORDER BY x DESC) FILTER (WHERE x > 1) FROM generate_series(1,3) AS g(x)",
        "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY x) FROM generate_series(1,5) AS g(x)",
        "SELECT count(*) OVER (PARTITION BY x % 2) FROM generate_series(1,4) AS g(x) ORDER BY x",
        "SELECT x, x - lag(x) OVER (ORDER BY x) FROM generate_series(1,3) AS g(x) ORDER BY x",
        "SELECT * FROM t WHERE EXISTS (SELECT 1 WHERE t.a = 10)",
        "SELECT EXISTS (SELECT 1 WHERE false)",
        "SELECT NULL IS NULL, NULL IS NOT NULL",
        "SELECT TRUE AND NULL, FALSE AND NULL, TRUE OR NULL, FALSE OR NULL",
        "SELECT 1 IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL",
        "SELECT CASE WHEN NULL THEN 1 ELSE 2 END",
        "SELECT COALESCE(NULL, NULL, 3)",
        "SELECT GREATEST(NULL, 1), LEAST(1, NULL)",
        "SELECT 1 BETWEEN NULL AND 2",
        "SELECT 1 IN (NULL, 1)",
        "SELECT 1 IN (NULL, 2)",
        "SELECT 2 NOT IN (NULL, 1)",
        "SELECT 'abc' LIKE 'a_c'",
        "SELECT 'abc' LIKE 'a/%' ESCAPE '/'",
        "SELECT 'abc' SIMILAR TO 'a(b|c)c'",
        "SELECT 'abc' ~ '^a'",
        "SELECT 'abc' ~* '^A'",
        "SELECT regexp_replace('aaa', 'a', 'b', 'g')",
        "SELECT regexp_replace('abc', 'a', 'b', 1, 0)",
        "SELECT to_char(now(), 'YYYY')",
        "SELECT date_trunc('hour', timestamp '2024-01-01 10:30')",
        "SELECT date_bin(interval '15 minutes', timestamp '2024-01-01 10:07', timestamp '2024-01-01 00:00')",
        "SELECT justify_interval(interval '1 day -1 hour')",
        "SELECT extract(dow from date '2024-01-07')",
        "SELECT extract(epoch from timestamp '2024-01-01 00:00:01')",
        "SELECT '1 day'::interval * 2",
        "SELECT '2024-01-01'::date + '1 day'::interval",
        "SELECT '2024-01-01'::date - '1 day'::interval",
        "SELECT now() - now()",
        "SELECT timestamp '2024-01-02' - timestamp '2024-01-01'",
        "SELECT format('%s %s', 1, 'a')",
        "SELECT encode('abc'::bytea, 'base64')",
        "SELECT decode('YWJj', 'base64')",
        "SELECT convert('abc'::bytea, 'UTF8', 'LATIN1')",
        "SELECT convert_from(convert_to('abc','UTF8'),'UTF8')",
        "SELECT position('b' in 'abc')",
        "SELECT substring('abc' from 2)",
        "SELECT substring('abc' from 'b')",
        "SELECT string_to_table('a,b', ',')",
        "SELECT array_to_json(ARRAY[1,2])",
        "SELECT row_to_json(row(1,'a'))",
        "SELECT to_jsonb(row(1,'a'))",
        "SELECT json_each('{\"a\":1}')",
        "SELECT * FROM json_each('{\"a\":1}')",
        "SELECT jsonb_path_query_first('{\"a\":1}', '$.a')",
        "SELECT pg_input_is_valid('1', 'int4')",
        "SELECT pg_input_error_info('x', 'int4')",
        "SELECT has_table_privilege('t', 'SELECT')",
        "SELECT has_database_privilege('postgres', 'CONNECT')",
        "SELECT array_position(ARRAY['a','b'],'b')",
        "SELECT array_remove(ARRAY[1,2,1],1)",
        "SELECT array_replace(ARRAY[1,2],2,3)",
        "SELECT cardinality(ARRAY[1,2])",
        "SELECT unnest(ARRAY[1,2])",
        "SELECT * FROM unnest(ARRAY[1,2]) AS u(x)",
        "SELECT * FROM generate_subscripts(ARRAY['a','b'], 1) AS g(i)",
        "SELECT jsonb_array_elements('[1,2]')",
        "SELECT trim_scale(1.500::numeric)",
        "SELECT scale(1.500::numeric)",
        "SELECT width_bucket(5.35, 0.024, 10.06, 5)",
        "SELECT power(2, 10)",
        "SELECT pg_size_pretty(100000)",
        "SELECT pg_size_bytes('10 MB')",
        "SELECT pg_current_wal_lsn()",
        "SELECT pg_walfile_name(pg_current_wal_lsn())",
        "SELECT inet_server_addr(), inet_server_port()",
        "SELECT localtimestamp(3)",
        "SELECT current_timestamp(0)",
        "SELECT date '2024-01-01' + interval '1 month'",
        "SELECT timestamp '2024-01-01' + integer '1'",
        "SELECT 3 / 2, 3 % 2, -3 / 2, -3 % 2",
        "SELECT 3.0 / 2, 3.0 % 2",
        "SELECT round(2.5), round(3.5), round(2.5::numeric), round(3.5::numeric)",
        "SELECT round(123.456, 2), trunc(123.456, 2)",
        "SELECT ceil(2.1), floor(2.9), sign(-5), sqrt(9), power(2, 3)",
        "SELECT abs(-5), mod(7, 3)",
        "SELECT greatest(1,2,3), least(1,2,3)",
        "SELECT to_char(123, '999')",
        "SELECT to_number('123.45', '999.99')",
        "SELECT to_date('2024-01-02', 'YYYY-MM-DD')",
        "SELECT to_timestamp('2024-01-02 03:04:05', 'YYYY-MM-DD HH24:MI:SS')",
    ];
    for sql in statements {
        match client.simple_query(sql) {
            Ok(results) => {
                let rows: Vec<String> = results.first().map(|r| r.rows.iter().take(4).map(|row| row.iter().map(|c| c.as_ref().map(|b| String::from_utf8_lossy(b).to_string()).unwrap_or_else(|| "NULL".into())).collect::<Vec<_>>().join(" | ")).collect()).unwrap_or_default();
                println!("PASS | {sql} | {}", rows.join(" ;; "));
            }
            Err(e) => println!("FAIL | {sql} | {} {}", e.sqlstate().unwrap_or("?"), e),
        }
    }
    client.close().ok();
    handle.shutdown();
    handle.wait();
}
