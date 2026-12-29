//! PostgreSQL index access-method support/opclass function names.
//!
//! These are mostly internal opclass support functions. They are registered
//! with PostgreSQL-compatible names and signatures so `pg_proc`/catalog
//! lookups see them. Where real opclass machinery is not exposed, they
//! provide safe callable sentinel behavior.

use rusty_types::datum::Datum;
use rusty_types::geometry::{Box as GeoBox, Point};
use rusty_types::oid::{
    OID_BOOL, OID_BOX, OID_BYTEA, OID_CHAR, OID_CIRCLE, OID_CSTRING, OID_FLOAT8, OID_INT2,
    OID_INT4, OID_INTERNAL, OID_JSONB, OID_POINT, OID_POLYGON, OID_TEXT, OID_TSQUERY,
    OID_TSVECTOR, OID_VOID,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::Registry;

const OID_ANYARRAY: u32 = 2277;
const OID_PG_BRIN_BLOOM_SUMMARY: u32 = 4600;
const OID_PG_BRIN_MINMAX_MULTI_SUMMARY: u32 = 4601;

fn null_internal(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn void_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn bool_false(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

fn char_zero(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("\0".to_owned()))
}

fn int2_zero(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(0))
}

fn int4_zero(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(0))
}

fn float8_zero(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(0.0))
}

fn box_zero(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Box(GeoBox {
        high: Point { x: 0.0, y: 0.0 },
        low: Point { x: 0.0, y: 0.0 },
    }))
}

fn gin_cmp_text(_args: &[Datum]) -> Result<Datum, FuncError> {
    // Compare two text arguments; used by gin_cmp_tslexeme/gin_compare_jsonb.
    let a = match _args.first() {
        Some(Datum::Text(v)) => v.as_str(),
        Some(Datum::Null) | None => return Ok(Datum::Int4(0)),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected text, got {}",
                other.type_name()
            )));
        }
    };
    let b = match _args.get(1) {
        Some(Datum::Text(v)) => v.as_str(),
        Some(Datum::Null) | None => return Ok(Datum::Int4(0)),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected text, got {}",
                other.type_name()
            )));
        }
    };
    Ok(Datum::Int4(match a.cmp(b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

fn gin_cmp_prefix(_args: &[Datum]) -> Result<Datum, FuncError> {
    // (text,text,int2,internal) -> int4. Compare prefix of a against b.
    let a = match _args.first() {
        Some(Datum::Text(v)) => v.as_str(),
        Some(Datum::Null) | None => return Ok(Datum::Int4(0)),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected text, got {}",
                other.type_name()
            )));
        }
    };
    let b = match _args.get(1) {
        Some(Datum::Text(v)) => v.as_str(),
        Some(Datum::Null) | None => return Ok(Datum::Int4(0)),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected text, got {}",
                other.type_name()
            )));
        }
    };
    // Conservative: if b is prefix of a, return 0; else compare.
    if a.starts_with(b) {
        Ok(Datum::Int4(0))
    } else {
        Ok(Datum::Int4(match a.cmp(b) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }))
    }
}

fn gist_translate_cmptype_common(args: &[Datum]) -> Result<Datum, FuncError> {
    // (int4) -> int2
    let v = match args.first() {
        Some(Datum::Int4(v)) => *v,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected integer, got {}",
                other.type_name()
            )));
        }
    };
    // Map compare type to ordering-ish smallint; identity is safe sentinel.
    let out = i16::try_from(v.clamp(-1, 1)).unwrap_or(0);
    Ok(Datum::Int2(out))
}

fn spg_poly_quad_compress(args: &[Datum]) -> Result<Datum, FuncError> {
    // (polygon) -> box
    let poly = match args.first() {
        Some(Datum::Polygon(p)) => p,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected polygon, got {}",
                other.type_name()
            )));
        }
    };
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for pt in &poly.0 {
        if pt.x < min_x {
            min_x = pt.x;
        }
        if pt.y < min_y {
            min_y = pt.y;
        }
        if pt.x > max_x {
            max_x = pt.x;
        }
        if pt.y > max_y {
            max_y = pt.y;
        }
    }
    if !min_x.is_finite() {
        return Ok(Datum::Null);
    }
    Ok(Datum::Box(GeoBox {
        high: Point { x: max_x, y: max_y },
        low: Point { x: min_x, y: min_y },
    }))
}

fn reg(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    func: crate::function::ScalarFn,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        Volatility::Immutable,
        false,
        Implementation::Scalar(func),
    )?;
    Ok(())
}

pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    // GIN
    reg(registry, "gin_cmp_prefix", &[OID_TEXT, OID_TEXT, OID_INT2, OID_INTERNAL], OID_INT4, gin_cmp_prefix)?;
    reg(registry, "gin_cmp_tslexeme", &[OID_TEXT, OID_TEXT], OID_INT4, gin_cmp_text)?;
    reg(registry, "gin_compare_jsonb", &[OID_TEXT, OID_TEXT], OID_INT4, gin_cmp_text)?;
    reg(registry, "gin_extract_jsonb", &[OID_JSONB, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gin_extract_jsonb_path", &[OID_JSONB, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gin_extract_jsonb_query", &[OID_JSONB, OID_INTERNAL, OID_INT2, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gin_extract_jsonb_query_path", &[OID_JSONB, OID_INTERNAL, OID_INT2, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    // gin_extract_tsquery overloads
    reg(registry, "gin_extract_tsquery", &[OID_TSVECTOR, OID_INTERNAL, OID_INT2, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gin_extract_tsquery", &[OID_TSQUERY, OID_INTERNAL, OID_INT2, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gin_extract_tsquery", &[OID_TSQUERY, OID_INTERNAL, OID_INT2, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    // gin_extract_tsvector overloads
    reg(registry, "gin_extract_tsvector", &[OID_TSVECTOR, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gin_extract_tsvector", &[OID_TSVECTOR, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    // gin_tsquery_consistent overloads
    reg(registry, "gin_tsquery_consistent", &[OID_INTERNAL, OID_INT2, OID_TSVECTOR, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gin_tsquery_consistent", &[OID_INTERNAL, OID_INT2, OID_TSQUERY, OID_INT4, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gin_tsquery_consistent", &[OID_INTERNAL, OID_INT2, OID_TSQUERY, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gin_tsquery_triconsistent", &[OID_INTERNAL, OID_INT2, OID_TSVECTOR, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_CHAR, char_zero)?;

    reg(registry, "ginarrayconsistent", &[OID_INTERNAL, OID_INT2, OID_ANYARRAY, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "ginarrayextract", &[OID_ANYARRAY, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "ginarrayextract", &[OID_ANYARRAY, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "ginarraytriconsistent", &[OID_INTERNAL, OID_INT2, OID_ANYARRAY, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_CHAR, char_zero)?;
    reg(registry, "ginqueryarrayextract", &[OID_ANYARRAY, OID_INTERNAL, OID_INT2, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;

    reg(registry, "gin_consistent_jsonb", &[OID_INTERNAL, OID_INT2, OID_JSONB, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gin_consistent_jsonb_path", &[OID_INTERNAL, OID_INT2, OID_JSONB, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gin_triconsistent_jsonb", &[OID_INTERNAL, OID_INT2, OID_JSONB, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_CHAR, char_zero)?;
    reg(registry, "gin_triconsistent_jsonb_path", &[OID_INTERNAL, OID_INT2, OID_JSONB, OID_INT4, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_CHAR, char_zero)?;
    // GiST
    reg(registry, "gist_box_consistent", &[OID_INTERNAL, OID_BOX, OID_INT2, 26 /*oid*/, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gist_box_distance", &[OID_INTERNAL, OID_BOX, OID_INT2, 26, OID_INTERNAL], OID_FLOAT8, float8_zero)?;
    reg(registry, "gist_box_penalty", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_box_picksplit", &[OID_INTERNAL, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_box_same", &[OID_BOX, OID_BOX, OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_box_union", &[OID_INTERNAL, OID_INTERNAL], OID_BOX, box_zero)?;
    reg(registry, "gist_circle_compress", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_circle_consistent", &[OID_INTERNAL, OID_CIRCLE, OID_INT2, 26, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gist_circle_distance", &[OID_INTERNAL, OID_CIRCLE, OID_INT2, 26, OID_INTERNAL], OID_FLOAT8, float8_zero)?;
    reg(registry, "gist_point_compress", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_point_consistent", &[OID_INTERNAL, OID_POINT, OID_INT2, 26, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gist_point_distance", &[OID_INTERNAL, OID_POINT, OID_INT2, 26, OID_INTERNAL], OID_FLOAT8, float8_zero)?;
    reg(registry, "gist_point_fetch", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_point_sortsupport", &[OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "gist_poly_compress", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "gist_poly_consistent", &[OID_INTERNAL, OID_POLYGON, OID_INT2, 26, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "gist_poly_distance", &[OID_INTERNAL, OID_POLYGON, OID_INT2, 26, OID_INTERNAL], OID_FLOAT8, float8_zero)?;
    reg(registry, "gist_translate_cmptype_common", &[OID_INT4], OID_INT2, gist_translate_cmptype_common)?;

    // SP-GiST
    reg(registry, "spg_bbox_quad_config", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_box_quad_choose", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_box_quad_config", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_box_quad_inner_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_box_quad_leaf_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "spg_box_quad_picksplit", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_kd_choose", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_kd_config", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_kd_inner_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_kd_picksplit", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_poly_quad_compress", &[OID_POLYGON], OID_BOX, spg_poly_quad_compress)?;
    reg(registry, "spg_quad_choose", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_quad_config", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_quad_inner_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_quad_leaf_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "spg_quad_picksplit", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_range_quad_choose", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_range_quad_config", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_range_quad_inner_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_range_quad_leaf_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "spg_range_quad_picksplit", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_text_choose", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_text_config", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_text_inner_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "spg_text_leaf_consistent", &[OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "spg_text_picksplit", &[OID_INTERNAL, OID_INTERNAL], OID_VOID, void_stub)?;

    // BRIN
    reg(registry, "brin_bloom_add_value", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_bloom_consistent", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INT4], OID_BOOL, bool_false)?;
    reg(registry, "brin_bloom_opcinfo", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "brin_bloom_options", &[OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "brin_bloom_summary_in", &[OID_CSTRING], OID_PG_BRIN_BLOOM_SUMMARY, null_internal)?;
    reg(registry, "brin_bloom_summary_out", &[OID_PG_BRIN_BLOOM_SUMMARY], OID_CSTRING, null_internal)?;
    reg(registry, "brin_bloom_summary_recv", &[OID_INTERNAL], OID_PG_BRIN_BLOOM_SUMMARY, null_internal)?;
    reg(registry, "brin_bloom_summary_send", &[OID_PG_BRIN_BLOOM_SUMMARY], OID_BYTEA, null_internal)?;
    reg(registry, "brin_bloom_union", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_inclusion_add_value", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_inclusion_consistent", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_inclusion_opcinfo", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "brin_inclusion_union", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_minmax_add_value", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_minmax_consistent", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_minmax_multi_add_value", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_minmax_multi_consistent", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL, OID_INT4], OID_BOOL, bool_false)?;
    reg(registry, "brin_minmax_multi_opcinfo", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "brin_minmax_multi_options", &[OID_INTERNAL], OID_VOID, void_stub)?;
    reg(registry, "brin_minmax_multi_summary_in", &[OID_CSTRING], OID_PG_BRIN_MINMAX_MULTI_SUMMARY, null_internal)?;
    reg(registry, "brin_minmax_multi_summary_out", &[OID_PG_BRIN_MINMAX_MULTI_SUMMARY], OID_CSTRING, null_internal)?;
    reg(registry, "brin_minmax_multi_summary_recv", &[OID_INTERNAL], OID_PG_BRIN_MINMAX_MULTI_SUMMARY, null_internal)?;
    reg(registry, "brin_minmax_multi_summary_send", &[OID_PG_BRIN_MINMAX_MULTI_SUMMARY], OID_BYTEA, null_internal)?;
    reg(registry, "brin_minmax_multi_union", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;
    reg(registry, "brin_minmax_opcinfo", &[OID_INTERNAL], OID_INTERNAL, null_internal)?;
    reg(registry, "brin_minmax_union", &[OID_INTERNAL, OID_INTERNAL, OID_INTERNAL], OID_BOOL, bool_false)?;

    Ok(())
}
