//! End-to-end tests for GIN/GiST/SP-GiST/BRIN index support function names.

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
            "rusty_server_index_support_{}_{}",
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

const INDEX_SUPPORT_FUNCS: &[&str] = &[
    "gin_cmp_prefix",
    "gin_cmp_tslexeme",
    "gin_compare_jsonb",
    "gin_extract_jsonb",
    "gin_extract_jsonb_path",
    "gin_extract_jsonb_query",
    "gin_extract_jsonb_query_path",
    "gin_extract_tsquery",
    "gin_extract_tsvector",
    "gin_tsquery_consistent",
    "gin_tsquery_triconsistent",
    "ginarrayconsistent",
    "ginarrayextract",
    "ginarraytriconsistent",
    "ginqueryarrayextract",
    "gin_consistent_jsonb",
    "gin_consistent_jsonb_path",
    "gin_triconsistent_jsonb",
    "gin_triconsistent_jsonb_path",
    "gist_box_consistent",
    "gist_box_penalty",
    "gist_box_picksplit",
    "gist_box_same",
    "gist_box_union",
    "gist_circle_compress",
    "gist_circle_consistent",
    "gist_point_compress",
    "gist_point_consistent",
    "gist_point_distance",
    "gist_point_fetch",
    "gist_point_sortsupport",
    "gist_poly_compress",
    "gist_poly_consistent",
    "gist_translate_cmptype_common",
    "spg_bbox_quad_config",
    "spg_box_quad_choose",
    "spg_box_quad_config",
    "spg_box_quad_inner_consistent",
    "spg_box_quad_leaf_consistent",
    "spg_box_quad_picksplit",
    "spg_kd_choose",
    "spg_kd_config",
    "spg_kd_inner_consistent",
    "spg_kd_picksplit",
    "spg_poly_quad_compress",
    "spg_quad_choose",
    "spg_quad_config",
    "spg_quad_inner_consistent",
    "spg_quad_leaf_consistent",
    "spg_quad_picksplit",
    "spg_range_quad_choose",
    "spg_range_quad_config",
    "spg_range_quad_inner_consistent",
    "spg_range_quad_leaf_consistent",
    "spg_range_quad_picksplit",
    "spg_text_choose",
    "spg_text_config",
    "spg_text_inner_consistent",
    "spg_text_leaf_consistent",
    "spg_text_picksplit",
    "brin_bloom_add_value",
    "brin_bloom_consistent",
    "brin_bloom_opcinfo",
    "brin_bloom_options",
    "brin_bloom_summary_in",
    "brin_bloom_summary_out",
    "brin_bloom_summary_recv",
    "brin_bloom_summary_send",
    "brin_bloom_union",
    "brin_inclusion_add_value",
    "brin_inclusion_consistent",
    "brin_inclusion_opcinfo",
    "brin_inclusion_union",
    "brin_minmax_add_value",
    "brin_minmax_consistent",
    "brin_minmax_multi_add_value",
    "brin_minmax_multi_consistent",
    "brin_minmax_multi_opcinfo",
    "brin_minmax_multi_options",
    "brin_minmax_multi_summary_in",
    "brin_minmax_multi_summary_out",
    "brin_minmax_multi_summary_recv",
    "brin_minmax_multi_summary_send",
    "brin_minmax_multi_union",
    "brin_minmax_opcinfo",
    "brin_minmax_union",
];

#[test]
fn index_support_functions_are_registered() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for name in INDEX_SUPPORT_FUNCS {
        let q = format!(
            "SELECT count(*) FROM pg_proc WHERE proname = '{}'",
            name
        );
        let res = run(&mut client, &q);
        let count = text(&res[0], 0, 0).expect("count");
        assert!(
            count.parse::<i64>().unwrap_or(0) > 0,
            "missing pg_proc entry for {name}"
        );
    }

    // Callable non-internal signatures
    let cmp = run(&mut client, "SELECT gin_cmp_tslexeme('a'::text, 'b'::text)");
    assert_eq!(text(&cmp[0], 0, 0).as_deref(), Some("-1"));

    let cmp2 = run(&mut client, "SELECT gin_compare_jsonb('b'::text, 'a'::text)");
    assert_eq!(text(&cmp2[0], 0, 0).as_deref(), Some("1"));

    let tr = run(&mut client, "SELECT gist_translate_cmptype_common(1)");
    assert_eq!(text(&tr[0], 0, 0).as_deref(), Some("1"));
}
