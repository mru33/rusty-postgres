//! Parameter names of built-in functions, used for named-argument notation.
//!
//! The names mirror the argument names shown in the PostgreSQL function
//! reference. `None` means the function has no fixed, documented parameter list
//! (for example variadic functions such as `json_build_object`).

/// Returns the parameter names of a built-in function in positional order.
#[must_use]
pub fn function_arg_names(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "lpad" | "rpad" => Some(&["string", "length", "fill"]),
        "substr" => Some(&["string", "from", "count"]),
        "substring" => Some(&["string", "from", "for"]),
        "replace" => Some(&["string", "from", "to"]),
        "translate" => Some(&["string", "from", "to"]),
        "split_part" => Some(&["string", "delimiter", "n"]),
        "strpos" => Some(&["string", "substring"]),
        "position" => Some(&["substring", "string"]),
        "trim" | "btrim" | "ltrim" | "rtrim" => Some(&["string", "characters"]),
        "left" | "right" => Some(&["string", "n"]),
        "repeat" => Some(&["string", "number"]),
        "starts_with" => Some(&["string", "prefix"]),
        "reverse" | "lower" | "upper" | "initcap" | "length" | "char_length"
        | "character_length" | "octet_length" | "md5" | "ascii" => Some(&["string"]),
        "regexp_replace" => Some(&["string", "pattern", "replacement", "flags"]),
        "regexp_match" => Some(&["string", "pattern", "flags"]),
        "regexp_matches" => Some(&["string", "pattern", "flags"]),
        "regexp_count" => Some(&["string", "pattern", "start", "flags"]),
        "round" | "trunc" => Some(&["v", "s"]),
        "power" | "pow" => Some(&["a", "b"]),
        "mod" => Some(&["y", "x"]),
        "abs" | "sqrt" | "ceil" | "ceiling" | "floor" | "sign" | "cbrt" | "exp" | "ln"
        | "degrees" | "radians" => Some(&["x"]),
        "date_part" | "date_trunc" => Some(&["field", "source"]),
        "to_char" => Some(&["timestamp", "text"]),
        "to_date" | "to_timestamp" => Some(&["text", "format"]),
        "pg_create_physical_replication_slot" => Some(&[
            "slot_name",
            "immediately_reserve",
            "temporary",
        ]),
        "pg_create_logical_replication_slot" => Some(&[
            "slot_name",
            "plugin",
            "temporary",
            "twophase",
        ]),
        "pg_copy_physical_replication_slot" => {
            Some(&["src_slot_name", "dst_slot_name", "temporary"])
        }
        "pg_copy_logical_replication_slot" => Some(&[
            "src_slot_name",
            "dst_slot_name",
            "temporary",
            "plugin",
        ]),
        "pg_drop_replication_slot" => Some(&["name"]),
        "pg_replication_slot_advance" => Some(&["slot_name", "upto_lsn"]),
        "pg_logical_emit_message" => Some(&["transactional", "prefix", "content"]),
        "pg_logical_slot_get_changes" | "pg_logical_slot_peek_changes"
        | "pg_logical_slot_get_binary_changes" | "pg_logical_slot_peek_binary_changes" => {
            Some(&["slot_name", "upto_lsn", "upto_nchanges", "options"])
        }
        "pg_replication_origin_create"
        | "pg_replication_origin_drop"
        | "pg_replication_origin_oid"
        | "pg_replication_origin_session_setup" => Some(&["node_name"]),
        "pg_replication_origin_advance" => Some(&["node_name", "pos"]),
        "pg_replication_origin_session_progress" => Some(&["flush"]),
        "pg_replication_origin_xact_setup" => Some(&["origin_lsn", "origin_timestamp"]),
        "pg_replication_origin_progress" => Some(&["node_name", "flush"]),
        "pg_get_publication_tables" => Some(&["pubname"]),
        "json_populate_record"
        | "jsonb_populate_record"
        | "json_populate_recordset"
        | "jsonb_populate_recordset"
        | "jsonb_populate_record_valid" => Some(&["base", "from_json"]),
        "json_to_record" | "jsonb_to_record" | "json_to_recordset" | "jsonb_to_recordset" => {
            Some(&["from_json"])
        }
        _ => None,
    }
}
