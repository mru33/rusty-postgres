//! Remaining PostgreSQL 18 support/internal/opclass/handler/I/O-like functions.
//!
//! These names are registered with PostgreSQL-compatible signatures so catalog
//! lookups see them. Where real subsystem behavior is not implemented, they
//! provide safe sentinel behavior (NULL/void).

use rusty_types::datum::Datum;

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::Registry;

fn ret_null(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn reg(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    vol: Volatility,
    strict: bool,
) -> Result<(), FuncError> {
    match registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        vol,
        strict,
        Implementation::Scalar(ret_null),
    ) {
        Ok(_) => Ok(()),
        Err(FuncError::InvalidArgument(msg))
            if msg.contains("already registered") || msg.contains("already exists") => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {

    reg(registry, "RI_FKey_cascade_del", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_cascade_upd", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_check_ins", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_check_upd", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_noaction_del", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_noaction_upd", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_restrict_del", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_restrict_upd", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_setdefault_del", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_setdefault_upd", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_setnull_del", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "RI_FKey_setnull_upd", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "any_in", &[2275], 2276, Volatility::Volatile, false)?;
    reg(registry, "any_out", &[2276], 2275, Volatility::Volatile, false)?;
    reg(registry, "any_value_transfn", &[2283, 2283], 2283, Volatility::Volatile, false)?;
    reg(registry, "anyarray_in", &[2275], 2277, Volatility::Volatile, false)?;
    reg(registry, "anyarray_out", &[2277], 2275, Volatility::Stable, false)?;
    reg(registry, "anyarray_recv", &[2281], 2277, Volatility::Stable, false)?;
    reg(registry, "anyarray_send", &[2277], 17, Volatility::Stable, false)?;
    reg(registry, "anycompatible_in", &[2275], 5077, Volatility::Volatile, false)?;
    reg(registry, "anycompatible_out", &[5077], 2275, Volatility::Volatile, false)?;
    reg(registry, "anycompatiblearray_in", &[2275], 5078, Volatility::Volatile, false)?;
    reg(registry, "anycompatiblearray_out", &[5078], 2275, Volatility::Stable, false)?;
    reg(registry, "anycompatiblearray_recv", &[2281], 5078, Volatility::Stable, false)?;
    reg(registry, "anycompatiblearray_send", &[5078], 17, Volatility::Stable, false)?;
    reg(registry, "anycompatiblemultirange_in", &[2275, 26, 23], 4538, Volatility::Stable, false)?;
    reg(registry, "anycompatiblemultirange_out", &[4538], 2275, Volatility::Stable, false)?;
    reg(registry, "anycompatiblenonarray_in", &[2275], 5079, Volatility::Volatile, false)?;
    reg(registry, "anycompatiblenonarray_out", &[5079], 2275, Volatility::Volatile, false)?;
    reg(registry, "anycompatiblerange_in", &[2275, 26, 23], 5080, Volatility::Stable, false)?;
    reg(registry, "anycompatiblerange_out", &[5080], 2275, Volatility::Stable, false)?;
    reg(registry, "anyelement_in", &[2275], 2283, Volatility::Volatile, false)?;
    reg(registry, "anyelement_out", &[2283], 2275, Volatility::Volatile, false)?;
    reg(registry, "anyenum_in", &[2275], 3500, Volatility::Volatile, false)?;
    reg(registry, "anyenum_out", &[3500], 2275, Volatility::Stable, false)?;
    reg(registry, "anymultirange_in", &[2275, 26, 23], 4537, Volatility::Stable, false)?;
    reg(registry, "anymultirange_out", &[4537], 2275, Volatility::Stable, false)?;
    reg(registry, "anynonarray_in", &[2275], 2776, Volatility::Volatile, false)?;
    reg(registry, "anynonarray_out", &[2776], 2275, Volatility::Volatile, false)?;
    reg(registry, "anyrange_in", &[2275, 26, 23], 3831, Volatility::Stable, false)?;
    reg(registry, "anyrange_out", &[3831], 2275, Volatility::Stable, false)?;
    reg(registry, "areajoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "areasel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "array_typanalyze", &[2281], 16, Volatility::Stable, false)?;
    reg(registry, "arraycontjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "arraycontsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "bernoulli", &[2281], 3310, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_add_sub_rel_state", &[25, 26, 18, 3220], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_create_empty_extension", &[25, 25, 16, 25, 1028, 1009, 1009], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_logical_slot_has_caught_up", &[19], 16, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_replorigin_advance", &[25, 3220], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_missing_value", &[26, 25, 25], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_array_pg_type_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_heap_pg_class_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_heap_relfilenode", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_index_pg_class_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_index_relfilenode", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_multirange_array_pg_type_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_multirange_pg_type_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_pg_authid_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_pg_enum_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_pg_tablespace_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_pg_type_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_toast_pg_class_oid", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_next_toast_relfilenode", &[26], 2278, Volatility::Volatile, false)?;
    reg(registry, "binary_upgrade_set_record_init_privs", &[16], 2278, Volatility::Volatile, false)?;
    reg(registry, "brinhandler", &[2281], 325, Volatility::Volatile, false)?;
    reg(registry, "bthandler", &[2281], 325, Volatility::Volatile, false)?;
    reg(registry, "bytea_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "contjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "contsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "date_skipsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "date_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "dispell_init", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "dispell_lexize", &[2281, 2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "dsimple_init", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "dsimple_lexize", &[2281, 2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "dsynonym_init", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "dsynonym_lexize", &[2281, 2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "eqjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "eqsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "ginhandler", &[2281], 325, Volatility::Volatile, false)?;
    reg(registry, "gisthandler", &[2281], 325, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_compress", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_consistent", &[2281, 2281, 23, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_consistent", &[2281, 3615, 21, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_penalty", &[2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_picksplit", &[2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_same", &[20, 20, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsquery_union", &[2281, 2281], 20, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_compress", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_consistent", &[2281, 3642, 23, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_consistent", &[2281, 3614, 21, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_decompress", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_options", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_penalty", &[2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_picksplit", &[2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_same", &[3642, 3642, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "gtsvector_union", &[2281, 2281], 3642, Volatility::Volatile, false)?;
    reg(registry, "gtsvectorin", &[2275], 3642, Volatility::Volatile, false)?;
    reg(registry, "gtsvectorout", &[3642], 2275, Volatility::Volatile, false)?;
    reg(registry, "hashhandler", &[2281], 325, Volatility::Volatile, false)?;
    reg(registry, "heap_tableam_handler", &[2281], 269, Volatility::Volatile, false)?;
    reg(registry, "iclikejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "iclikesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "icnlikejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "icnlikesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "icregexeqjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "icregexeqsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "icregexnejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "icregexnesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "inet_gist_compress", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "inet_gist_consistent", &[2281, 869, 21, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "inet_gist_fetch", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "inet_gist_penalty", &[2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "inet_gist_picksplit", &[2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "inet_gist_same", &[869, 869, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "inet_gist_union", &[2281, 2281], 869, Volatility::Volatile, false)?;
    reg(registry, "inet_spg_choose", &[2281, 2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "inet_spg_config", &[2281, 2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "inet_spg_inner_consistent", &[2281, 2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "inet_spg_leaf_consistent", &[2281, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "inet_spg_picksplit", &[2281, 2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "interval_avg_accum", &[2281, 1186], 2281, Volatility::Volatile, false)?;
    reg(registry, "interval_avg_accum_inv", &[2281, 1186], 2281, Volatility::Volatile, false)?;
    reg(registry, "interval_avg_combine", &[2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "interval_avg_deserialize", &[17, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "interval_avg_serialize", &[2281], 17, Volatility::Volatile, false)?;
    reg(registry, "likejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "likesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "macaddr_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "matchingjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "matchingsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "multirange", &[3831], 4537, Volatility::Volatile, false)?;
    reg(registry, "multirange_agg_finalfn", &[2281, 4537], 4537, Volatility::Volatile, false)?;
    reg(registry, "multirange_agg_transfn", &[2281, 4537], 2281, Volatility::Volatile, false)?;
    reg(registry, "multirange_gist_compress", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "multirange_gist_consistent", &[2281, 4537, 21, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "multirange_intersect_agg_transfn", &[4537, 4537], 4537, Volatility::Volatile, false)?;
    reg(registry, "multirange_typanalyze", &[2281], 16, Volatility::Stable, false)?;
    reg(registry, "multirangesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "neqjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "neqsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "network_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "networkjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "networksel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "nlikejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "nlikesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "numeric_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "pg_get_aios", &[], 2249, Volatility::Volatile, false)?;
    reg(registry, "pg_get_backend_memory_contexts", &[], 2249, Volatility::Volatile, false)?;
    reg(registry, "pg_get_loaded_modules", &[], 2249, Volatility::Volatile, false)?;
    reg(registry, "pg_get_shmem_allocations", &[], 2249, Volatility::Volatile, false)?;
    reg(registry, "pg_get_shmem_allocations_numa", &[], 2249, Volatility::Volatile, false)?;
    reg(registry, "pg_get_statisticsobjdef_columns", &[26], 25, Volatility::Stable, false)?;
    reg(registry, "pg_get_statisticsobjdef_expressions", &[26], 1009, Volatility::Stable, false)?;
    reg(registry, "pg_get_wal_resource_managers", &[], 2249, Volatility::Volatile, false)?;
    reg(registry, "pg_mcv_list_items", &[5017], 2249, Volatility::Stable, true)?;
    reg(registry, "pg_stop_making_pinned_objects", &[], 2278, Volatility::Volatile, false)?;
    reg(registry, "pg_sync_replication_slots", &[], 2278, Volatility::Volatile, false)?;
    reg(registry, "positionjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "positionsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "prefixjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "prefixsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "prsd_end", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "prsd_headline", &[2281, 2281, 3615], 2281, Volatility::Volatile, false)?;
    reg(registry, "prsd_lextype", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "prsd_nexttoken", &[2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "prsd_start", &[2281, 23], 2281, Volatility::Volatile, false)?;
    reg(registry, "range_agg_finalfn", &[2281, 3831], 4537, Volatility::Volatile, false)?;
    reg(registry, "range_agg_transfn", &[2281, 3831], 2281, Volatility::Volatile, false)?;
    reg(registry, "range_contains_elem_support", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "range_gist_consistent", &[2281, 3831, 21, 26, 2281], 16, Volatility::Volatile, false)?;
    reg(registry, "range_gist_penalty", &[2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "range_gist_picksplit", &[2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "range_gist_same", &[3831, 3831, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "range_gist_union", &[2281, 2281], 3831, Volatility::Volatile, false)?;
    reg(registry, "range_intersect_agg_transfn", &[3831, 3831], 3831, Volatility::Volatile, false)?;
    reg(registry, "range_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "range_typanalyze", &[2281], 16, Volatility::Stable, false)?;
    reg(registry, "rangesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "regexeqjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "regexeqsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "regexnejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "regexnesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "scalargejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "scalargesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "scalargtjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "scalargtsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "scalarlejoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "scalarlesel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "scalarltjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "scalarltsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "spghandler", &[2281], 325, Volatility::Volatile, false)?;
    reg(registry, "system", &[2281], 3310, Volatility::Volatile, false)?;
    reg(registry, "thesaurus_init", &[2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "thesaurus_lexize", &[2281, 2281, 2281, 2281], 2281, Volatility::Volatile, false)?;
    reg(registry, "timestamp_skipsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "timestamp_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "ts_typanalyze", &[2281], 16, Volatility::Stable, false)?;
    reg(registry, "tsmatchjoinsel", &[2281, 26, 2281, 21, 2281], 701, Volatility::Stable, false)?;
    reg(registry, "tsmatchsel", &[2281, 26, 2281, 23], 701, Volatility::Stable, false)?;
    reg(registry, "unique_key_recheck", &[], 2279, Volatility::Volatile, false)?;
    reg(registry, "uuid_skipsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "uuid_sortsupport", &[2281], 2278, Volatility::Volatile, false)?;
    reg(registry, "varchar", &[19], 1043, Volatility::Volatile, false)?;
    reg(registry, "varchar", &[1043, 23, 16], 1043, Volatility::Volatile, false)?;
    Ok(())
}
