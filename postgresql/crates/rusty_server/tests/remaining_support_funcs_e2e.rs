//! End-to-end tests for remaining support/internal/opclass/handler/I/O-like functions.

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
            "rusty_server_remaining_support_{}_{}",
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

const MISSING_NAMES: &[&str] = &[
"RI_FKey_cascade_del",
    "RI_FKey_cascade_upd",
    "RI_FKey_check_ins",
    "RI_FKey_check_upd",
    "RI_FKey_noaction_del",
    "RI_FKey_noaction_upd",
    "RI_FKey_restrict_del",
    "RI_FKey_restrict_upd",
    "RI_FKey_setdefault_del",
    "RI_FKey_setdefault_upd",
    "RI_FKey_setnull_del",
    "RI_FKey_setnull_upd",
    "any_in",
    "any_out",
    "any_value_transfn",
    "anyarray_in",
    "anyarray_out",
    "anyarray_recv",
    "anyarray_send",
    "anycompatible_in",
    "anycompatible_out",
    "anycompatiblearray_in",
    "anycompatiblearray_out",
    "anycompatiblearray_recv",
    "anycompatiblearray_send",
    "anycompatiblemultirange_in",
    "anycompatiblemultirange_out",
    "anycompatiblenonarray_in",
    "anycompatiblenonarray_out",
    "anycompatiblerange_in",
    "anycompatiblerange_out",
    "anyelement_in",
    "anyelement_out",
    "anyenum_in",
    "anyenum_out",
    "anymultirange_in",
    "anymultirange_out",
    "anynonarray_in",
    "anynonarray_out",
    "anyrange_in",
    "anyrange_out",
    "areajoinsel",
    "areasel",
    "array_typanalyze",
    "arraycontjoinsel",
    "arraycontsel",
    "bernoulli",
    "binary_upgrade_add_sub_rel_state",
    "binary_upgrade_create_empty_extension",
    "binary_upgrade_logical_slot_has_caught_up",
    "binary_upgrade_replorigin_advance",
    "binary_upgrade_set_missing_value",
    "binary_upgrade_set_next_array_pg_type_oid",
    "binary_upgrade_set_next_heap_pg_class_oid",
    "binary_upgrade_set_next_heap_relfilenode",
    "binary_upgrade_set_next_index_pg_class_oid",
    "binary_upgrade_set_next_index_relfilenode",
    "binary_upgrade_set_next_multirange_array_pg_type_oid",
    "binary_upgrade_set_next_multirange_pg_type_oid",
    "binary_upgrade_set_next_pg_authid_oid",
    "binary_upgrade_set_next_pg_enum_oid",
    "binary_upgrade_set_next_pg_tablespace_oid",
    "binary_upgrade_set_next_pg_type_oid",
    "binary_upgrade_set_next_toast_pg_class_oid",
    "binary_upgrade_set_next_toast_relfilenode",
    "binary_upgrade_set_record_init_privs",
    "brinhandler",
    "bthandler",
    "bytea_sortsupport",
    "contjoinsel",
    "contsel",
    "date_skipsupport",
    "date_sortsupport",
    "dispell_init",
    "dispell_lexize",
    "dsimple_init",
    "dsimple_lexize",
    "dsynonym_init",
    "dsynonym_lexize",
    "eqjoinsel",
    "eqsel",
    "ginhandler",
    "gisthandler",
    "gtsquery_compress",
    "gtsquery_consistent",
    "gtsquery_penalty",
    "gtsquery_picksplit",
    "gtsquery_same",
    "gtsquery_union",
    "gtsvector_compress",
    "gtsvector_consistent",
    "gtsvector_decompress",
    "gtsvector_options",
    "gtsvector_penalty",
    "gtsvector_picksplit",
    "gtsvector_same",
    "gtsvector_union",
    "gtsvectorin",
    "gtsvectorout",
    "hashhandler",
    "heap_tableam_handler",
    "iclikejoinsel",
    "iclikesel",
    "icnlikejoinsel",
    "icnlikesel",
    "icregexeqjoinsel",
    "icregexeqsel",
    "icregexnejoinsel",
    "icregexnesel",
    "inet_gist_compress",
    "inet_gist_consistent",
    "inet_gist_fetch",
    "inet_gist_penalty",
    "inet_gist_picksplit",
    "inet_gist_same",
    "inet_gist_union",
    "inet_spg_choose",
    "inet_spg_config",
    "inet_spg_inner_consistent",
    "inet_spg_leaf_consistent",
    "inet_spg_picksplit",
    "interval_avg_accum",
    "interval_avg_accum_inv",
    "interval_avg_combine",
    "interval_avg_deserialize",
    "interval_avg_serialize",
    "likejoinsel",
    "likesel",
    "macaddr_sortsupport",
    "matchingjoinsel",
    "matchingsel",
    "multirange",
    "multirange_agg_finalfn",
    "multirange_agg_transfn",
    "multirange_gist_compress",
    "multirange_gist_consistent",
    "multirange_intersect_agg_transfn",
    "multirange_typanalyze",
    "multirangesel",
    "neqjoinsel",
    "neqsel",
    "network_sortsupport",
    "networkjoinsel",
    "networksel",
    "nlikejoinsel",
    "nlikesel",
    "numeric_sortsupport",
    "pg_get_aios",
    "pg_get_backend_memory_contexts",
    "pg_get_loaded_modules",
    "pg_get_shmem_allocations",
    "pg_get_shmem_allocations_numa",
    "pg_get_statisticsobjdef_columns",
    "pg_get_statisticsobjdef_expressions",
    "pg_get_wal_resource_managers",
    "pg_mcv_list_items",
    "pg_stop_making_pinned_objects",
    "pg_sync_replication_slots",
    "positionjoinsel",
    "positionsel",
    "prefixjoinsel",
    "prefixsel",
    "prsd_end",
    "prsd_headline",
    "prsd_lextype",
    "prsd_nexttoken",
    "prsd_start",
    "range_agg_finalfn",
    "range_agg_transfn",
    "range_contains_elem_support",
    "range_gist_consistent",
    "range_gist_penalty",
    "range_gist_picksplit",
    "range_gist_same",
    "range_gist_union",
    "range_intersect_agg_transfn",
    "range_sortsupport",
    "range_typanalyze",
    "rangesel",
    "regexeqjoinsel",
    "regexeqsel",
    "regexnejoinsel",
    "regexnesel",
    "scalargejoinsel",
    "scalargesel",
    "scalargtjoinsel",
    "scalargtsel",
    "scalarlejoinsel",
    "scalarlesel",
    "scalarltjoinsel",
    "scalarltsel",
    "spghandler",
    "system",
    "thesaurus_init",
    "thesaurus_lexize",
    "timestamp_skipsupport",
    "timestamp_sortsupport",
    "ts_typanalyze",
    "tsmatchjoinsel",
    "tsmatchsel",
    "unique_key_recheck",
    "uuid_skipsupport",
    "uuid_sortsupport",
    "varchar"
];

#[test]
fn remaining_support_functions_are_registered_in_pg_proc() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for name in MISSING_NAMES {
        let q = format!(
            "SELECT count(*) FROM pg_proc WHERE proname = '{}'",
            name
        );
        let res = run(&mut client, &q);
        let count = text(&res[0], 0, 0).unwrap();
        assert_ne!(count.as_str(), "0", "missing pg_proc row for {name}");
    }

    handle.shutdown();
}
