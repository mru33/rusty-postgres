//! PostgreSQL hash functions and the lookup3-based `hash_bytes` family.
//!
//! The byte-oriented algorithms mirror `src/common/hashfn.c` and the type
//! specific wrappers mirror `src/backend/access/hash/hashfunc.c` and the
//! datatype modules. Results therefore match PostgreSQL for the represented
//! values.

use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::jsonb::Jsonb;
use rusty_types::network::Inet;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET,
    OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_JSONB, OID_MACADDR, OID_MACADDR8, OID_NAME,
    OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PG_LSN, OID_TEXT, OID_TID, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_UUID, OID_XID, OID_XID8,
};
use rusty_types::range::{Bound, MultirangeDatum, Range, RangeDatum};

use crate::error::FuncError;
use crate::function::ScalarFn;
use crate::privilege::{AclItem, parse_acl_item};
use crate::record::{RecordValue, record_fields};
use crate::registry::{OID_ANY, Registry, scalar};

/// Canonical quiet NaN bit pattern used by PostgreSQL's `get_float8_nan()`.
const FLOAT8_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// PostgreSQL `RANGE_EMPTY`.
const RANGE_EMPTY: u32 = 0x01;
/// PostgreSQL `RANGE_LB_INC`.
const RANGE_LB_INC: u32 = 0x02;
/// PostgreSQL `RANGE_UB_INC`.
const RANGE_UB_INC: u32 = 0x04;
/// PostgreSQL `RANGE_LB_INF`.
const RANGE_LB_INF: u32 = 0x08;
/// PostgreSQL `RANGE_UB_INF`.
const RANGE_UB_INF: u32 = 0x10;

/// Registers PostgreSQL's hash functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let int2 = &[OID_INT2];
    let int4 = &[OID_INT4];
    let int8 = &[OID_INT8];
    let oid = &[OID_OID];
    let char_type = &[OID_CHAR];
    let bool_type = &[OID_BOOL];
    let xid = &[OID_XID];
    let xid8 = &[OID_XID8];
    let tid = &[OID_TID];
    let cid = &[OID_CID];
    let oidvector = &[OID_OIDVECTOR];
    let float4 = &[OID_FLOAT4];
    let float8 = &[OID_FLOAT8];
    let numeric = &[OID_NUMERIC];
    let text = &[OID_TEXT];
    let name = &[OID_NAME];
    let bpchar = &[OID_BPCHAR];
    let bytea = &[OID_BYTEA];
    let date = &[OID_DATE];
    let inet = &[OID_INET];
    let macaddr = &[OID_MACADDR];
    let macaddr8 = &[OID_MACADDR8];
    let anyarray = &[OID_ANY];
    let anyrange = &[OID_ANY];
    let anymultirange = &[OID_ANY];
    let anyenum = &[OID_ANY];
    let anyvarlena = &[OID_ANY];

    scalar(registry, "hashint2", int2, OID_INT4, true, hashint2)?;
    scalar(
        registry,
        "hashint2extended",
        &[OID_INT2, OID_INT8],
        OID_INT8,
        true,
        hashint2extended,
    )?;
    scalar(registry, "hashint4", int4, OID_INT4, true, hashint4)?;
    scalar(
        registry,
        "hashint4extended",
        &[OID_INT4, OID_INT8],
        OID_INT8,
        true,
        hashint4extended,
    )?;
    scalar(registry, "hashint8", int8, OID_INT4, true, hashint8)?;
    scalar(
        registry,
        "hashint8extended",
        &[OID_INT8, OID_INT8],
        OID_INT8,
        true,
        hashint8extended,
    )?;
    scalar(registry, "hashoid", oid, OID_INT4, true, hashoid)?;
    scalar(
        registry,
        "hashoidextended",
        &[OID_OID, OID_INT8],
        OID_INT8,
        true,
        hashoidextended,
    )?;
    scalar(registry, "hashchar", char_type, OID_INT4, true, hashchar)?;
    scalar(
        registry,
        "hashcharextended",
        &[OID_CHAR, OID_INT8],
        OID_INT8,
        true,
        hashcharextended,
    )?;
    scalar(registry, "hashbool", bool_type, OID_INT4, true, hashbool)?;
    scalar(
        registry,
        "hashboolextended",
        &[OID_BOOL, OID_INT8],
        OID_INT8,
        true,
        hashboolextended,
    )?;
    scalar(registry, "hashxid", xid, OID_INT4, true, hashxid)?;
    scalar(
        registry,
        "hashxidextended",
        &[OID_XID, OID_INT8],
        OID_INT8,
        true,
        hashxidextended,
    )?;
    scalar(registry, "hashxid8", xid8, OID_INT4, true, hashxid8)?;
    scalar(
        registry,
        "hashxid8extended",
        &[OID_XID8, OID_INT8],
        OID_INT8,
        true,
        hashxid8extended,
    )?;
    scalar(registry, "hashtid", tid, OID_INT4, true, hashtid)?;
    scalar(
        registry,
        "hashtidextended",
        &[OID_TID, OID_INT8],
        OID_INT8,
        true,
        hashtidextended,
    )?;
    scalar(registry, "hashcid", cid, OID_INT4, true, hashcid)?;
    scalar(
        registry,
        "hashcidextended",
        &[OID_CID, OID_INT8],
        OID_INT8,
        true,
        hashcidextended,
    )?;
    scalar(
        registry,
        "hashoidvector",
        oidvector,
        OID_INT4,
        true,
        hashoidvector,
    )?;
    scalar(
        registry,
        "hashoidvectorextended",
        &[OID_OIDVECTOR, OID_INT8],
        OID_INT8,
        true,
        hashoidvectorextended,
    )?;
    scalar(registry, "hashfloat4", float4, OID_INT4, true, hashfloat4)?;
    scalar(
        registry,
        "hashfloat4extended",
        &[OID_FLOAT4, OID_INT8],
        OID_INT8,
        true,
        hashfloat4extended,
    )?;
    scalar(registry, "hashfloat8", float8, OID_INT4, true, hashfloat8)?;
    scalar(
        registry,
        "hashfloat8extended",
        &[OID_FLOAT8, OID_INT8],
        OID_INT8,
        true,
        hashfloat8extended,
    )?;
    scalar(
        registry,
        "hash_numeric",
        numeric,
        OID_INT4,
        true,
        hash_numeric,
    )?;
    scalar(
        registry,
        "hash_numeric_extended",
        &[OID_NUMERIC, OID_INT8],
        OID_INT8,
        true,
        hash_numeric_extended,
    )?;
    scalar(registry, "hashtext", text, OID_INT4, true, hashtext)?;
    scalar(
        registry,
        "hashtextextended",
        &[OID_TEXT, OID_INT8],
        OID_INT8,
        true,
        hashtextextended,
    )?;
    scalar(registry, "hashname", name, OID_INT4, true, hashname)?;
    scalar(
        registry,
        "hashnameextended",
        &[OID_NAME, OID_INT8],
        OID_INT8,
        true,
        hashnameextended,
    )?;
    scalar(registry, "hashbpchar", bpchar, OID_INT4, true, hashbpchar)?;
    scalar(
        registry,
        "hashbpcharextended",
        &[OID_BPCHAR, OID_INT8],
        OID_INT8,
        true,
        hashbpcharextended,
    )?;
    scalar(registry, "hashbytea", bytea, OID_INT4, true, hashbytea)?;
    scalar(
        registry,
        "hashbyteaextended",
        &[OID_BYTEA, OID_INT8],
        OID_INT8,
        true,
        hashbyteaextended,
    )?;
    scalar(
        registry,
        "hashvarlena",
        anyvarlena,
        OID_INT4,
        true,
        hashvarlena,
    )?;
    scalar(
        registry,
        "hashvarlenaextended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hashvarlenaextended,
    )?;
    scalar(registry, "hashdate", date, OID_INT4, true, hashdate)?;
    scalar(
        registry,
        "hashdateextended",
        &[OID_DATE, OID_INT8],
        OID_INT8,
        true,
        hashdateextended,
    )?;
    scalar(registry, "time_hash", &[OID_TIME], OID_INT4, true, time_hash)?;
    scalar(
        registry,
        "time_hash_extended",
        &[OID_TIME, OID_INT8],
        OID_INT8,
        true,
        time_hash_extended,
    )?;
    scalar(
        registry,
        "timetz_hash",
        &[OID_TIMETZ],
        OID_INT4,
        true,
        timetz_hash,
    )?;
    scalar(
        registry,
        "timetz_hash_extended",
        &[OID_TIMETZ, OID_INT8],
        OID_INT8,
        true,
        timetz_hash_extended,
    )?;
    scalar(
        registry,
        "timestamp_hash",
        &[OID_TIMESTAMP],
        OID_INT4,
        true,
        timestamp_hash,
    )?;
    scalar(
        registry,
        "timestamp_hash_extended",
        &[OID_TIMESTAMP, OID_INT8],
        OID_INT8,
        true,
        timestamp_hash_extended,
    )?;
    scalar(
        registry,
        "timestamptz_hash",
        &[OID_TIMESTAMPTZ],
        OID_INT4,
        true,
        timestamptz_hash,
    )?;
    scalar(
        registry,
        "timestamptz_hash_extended",
        &[OID_TIMESTAMPTZ, OID_INT8],
        OID_INT8,
        true,
        timestamptz_hash_extended,
    )?;
    scalar(
        registry,
        "interval_hash",
        &[OID_INTERVAL],
        OID_INT4,
        true,
        interval_hash,
    )?;
    scalar(
        registry,
        "interval_hash_extended",
        &[OID_INTERVAL, OID_INT8],
        OID_INT8,
        true,
        interval_hash_extended,
    )?;
    scalar(
        registry,
        "uuid_hash",
        &[OID_UUID],
        OID_INT4,
        true,
        uuid_hash,
    )?;
    scalar(
        registry,
        "uuid_hash_extended",
        &[OID_UUID, OID_INT8],
        OID_INT8,
        true,
        uuid_hash_extended,
    )?;
    scalar(
        registry,
        "pg_lsn_hash",
        &[OID_PG_LSN],
        OID_INT4,
        true,
        pg_lsn_hash,
    )?;
    scalar(
        registry,
        "pg_lsn_hash_extended",
        &[OID_PG_LSN, OID_INT8],
        OID_INT8,
        true,
        pg_lsn_hash_extended,
    )?;
    scalar(
        registry,
        "jsonb_hash_extended",
        &[OID_JSONB, OID_INT8],
        OID_INT8,
        true,
        jsonb_hash_extended,
    )?;
    scalar(registry, "hashinet", inet, OID_INT4, true, hashinet)?;
    scalar(
        registry,
        "hashinetextended",
        &[OID_INET, OID_INT8],
        OID_INT8,
        true,
        hashinetextended,
    )?;
    scalar(
        registry,
        "hashmacaddr",
        macaddr,
        OID_INT4,
        true,
        hashmacaddr,
    )?;
    scalar(
        registry,
        "hashmacaddrextended",
        &[OID_MACADDR, OID_INT8],
        OID_INT8,
        true,
        hashmacaddrextended,
    )?;
    scalar(
        registry,
        "hashmacaddr8",
        macaddr8,
        OID_INT4,
        true,
        hashmacaddr8,
    )?;
    scalar(
        registry,
        "hashmacaddr8extended",
        &[OID_MACADDR8, OID_INT8],
        OID_INT8,
        true,
        hashmacaddr8extended,
    )?;
    scalar(registry, "hash_array", anyarray, OID_INT4, true, hash_array)?;
    scalar(
        registry,
        "hash_array_extended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hash_array_extended,
    )?;
    scalar(registry, "hash_range", anyrange, OID_INT4, true, hash_range)?;
    scalar(
        registry,
        "hash_range_extended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hash_range_extended,
    )?;
    scalar(
        registry,
        "hash_multirange",
        anymultirange,
        OID_INT4,
        true,
        hash_multirange,
    )?;
    scalar(
        registry,
        "hash_multirange_extended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hash_multirange_extended,
    )?;
    scalar(registry, "hashenum", anyenum, OID_INT4, true, hashenum)?;
    scalar(
        registry,
        "hashenumextended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hashenumextended,
    )?;
    scalar(
        registry,
        "hash_record",
        &[OID_ANY],
        OID_INT4,
        true,
        hash_record,
    )?;
    scalar(
        registry,
        "hash_record_extended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hash_record_extended,
    )?;
    scalar(
        registry,
        "hash_aclitem",
        &[OID_ANY],
        OID_INT4,
        true,
        hash_aclitem,
    )?;
    scalar(
        registry,
        "hash_aclitem_extended",
        &[OID_ANY, OID_INT8],
        OID_INT8,
        true,
        hash_aclitem_extended,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// hash_bytes family (src/common/hashfn.c)
// ---------------------------------------------------------------------------

/// Mixes three 32-bit values reversibly (PostgreSQL's `mix` macro).
fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    let (mut x, mut y, mut z) = (*a, *b, *c);
    x = x.wrapping_sub(z);
    x ^= z.rotate_left(4);
    z = z.wrapping_add(y);
    y = y.wrapping_sub(x);
    y ^= x.rotate_left(6);
    x = x.wrapping_add(z);
    z = z.wrapping_sub(y);
    z ^= y.rotate_left(8);
    y = y.wrapping_add(x);
    x = x.wrapping_sub(z);
    x ^= z.rotate_left(16);
    z = z.wrapping_add(y);
    y = y.wrapping_sub(x);
    y ^= x.rotate_left(19);
    x = x.wrapping_add(z);
    z = z.wrapping_sub(y);
    z ^= y.rotate_left(4);
    y = y.wrapping_add(x);
    *a = x;
    *b = y;
    *c = z;
}

/// Final mixing of three 32-bit values into `c` (PostgreSQL's `final`).
fn final_mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    let (mut x, mut y, mut z) = (*a, *b, *c);
    z ^= y;
    z = z.wrapping_sub(y.rotate_left(14));
    x ^= z;
    x = x.wrapping_sub(z.rotate_left(11));
    y ^= x;
    y = y.wrapping_sub(x.rotate_left(25));
    z ^= y;
    z = z.wrapping_sub(y.rotate_left(16));
    x ^= z;
    x = x.wrapping_sub(z.rotate_left(4));
    y ^= x;
    y = y.wrapping_sub(x.rotate_left(14));
    z ^= y;
    z = z.wrapping_sub(y.rotate_left(24));
    *a = x;
    *b = y;
    *c = z;
}

/// Loads four bytes as a native-endian 32-bit word.
fn load_u32(bytes: &[u8]) -> u32 {
    u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Adds the final 0..11 bytes, matching PostgreSQL's endian-specific tail.
fn add_tail(a: &mut u32, b: &mut u32, c: &mut u32, rest: &[u8]) {
    #[cfg(target_endian = "little")]
    {
        for (index, byte) in rest.iter().enumerate() {
            let byte = u32::from(*byte);
            match index {
                0..=3 => *a = a.wrapping_add(byte << (index * 8)),
                4..=7 => *b = b.wrapping_add(byte << ((index - 4) * 8)),
                8..=10 => *c = c.wrapping_add(byte << ((index - 7) * 8)),
                _ => {}
            }
        }
    }
    #[cfg(target_endian = "big")]
    {
        for (index, byte) in rest.iter().enumerate() {
            let byte = u32::from(*byte);
            match index {
                0..=3 => *a = a.wrapping_add(byte << ((3 - index) * 8)),
                4..=7 => *b = b.wrapping_add(byte << ((7 - index) * 8)),
                8..=10 => *c = c.wrapping_add(byte << ((11 - index) * 8)),
                _ => {}
            }
        }
    }
}

/// PostgreSQL `hash_bytes`: hashes a byte string to 32 bits.
fn hash_bytes(key: &[u8]) -> u32 {
    let len = key.len() as u32;
    let mut a = 0x9e37_79b9u32.wrapping_add(len).wrapping_add(3_923_095);
    let mut b = a;
    let mut c = a;
    let mut rest = key;
    while rest.len() >= 12 {
        a = a.wrapping_add(load_u32(&rest[0..4]));
        b = b.wrapping_add(load_u32(&rest[4..8]));
        c = c.wrapping_add(load_u32(&rest[8..12]));
        mix(&mut a, &mut b, &mut c);
        rest = &rest[12..];
    }
    add_tail(&mut a, &mut b, &mut c, rest);
    final_mix(&mut a, &mut b, &mut c);
    c
}

/// PostgreSQL `hash_bytes_extended`: hashes a byte string to 64 bits with a seed.
fn hash_bytes_extended(key: &[u8], seed: u64) -> u64 {
    let len = key.len() as u32;
    let mut a = 0x9e37_79b9u32.wrapping_add(len).wrapping_add(3_923_095);
    let mut b = a;
    let mut c = a;
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    let mut rest = key;
    while rest.len() >= 12 {
        a = a.wrapping_add(load_u32(&rest[0..4]));
        b = b.wrapping_add(load_u32(&rest[4..8]));
        c = c.wrapping_add(load_u32(&rest[8..12]));
        mix(&mut a, &mut b, &mut c);
        rest = &rest[12..];
    }
    add_tail(&mut a, &mut b, &mut c, rest);
    final_mix(&mut a, &mut b, &mut c);
    (u64::from(b) << 32) | u64::from(c)
}

/// PostgreSQL `hash_bytes_uint32`: hashes a 32-bit value to 32 bits.
fn hash_bytes_uint32(key: u32) -> u32 {
    let mut a = 0x9e37_79b9u32.wrapping_add(4).wrapping_add(3_923_095);
    let mut b = a;
    let mut c = a;
    a = a.wrapping_add(key);
    final_mix(&mut a, &mut b, &mut c);
    c
}

/// PostgreSQL `hash_bytes_uint32_extended`: hashes a 32-bit value with a seed.
fn hash_bytes_uint32_extended(key: u32, seed: u64) -> u64 {
    let mut a = 0x9e37_79b9u32.wrapping_add(4).wrapping_add(3_923_095);
    let mut b = a;
    let mut c = a;
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    a = a.wrapping_add(key);
    final_mix(&mut a, &mut b, &mut c);
    (u64::from(b) << 32) | u64::from(c)
}

/// PostgreSQL's `ROTATE_HIGH_AND_LOW_32BITS`.
fn rotate_high_and_low_32bits(value: u64) -> u64 {
    ((value << 1) & 0xffff_fffe_ffff_fffe) | ((value >> 31) & 0x0000_0001_0000_0001)
}

// ---------------------------------------------------------------------------
// Per-datatype 32-bit and 64-bit hash helpers
// ---------------------------------------------------------------------------

fn hash_int2(value: i16) -> u32 {
    hash_bytes_uint32(i32::from(value) as u32)
}

fn hash_int2_extended(value: i16, seed: u64) -> u64 {
    hash_bytes_uint32_extended(i32::from(value) as u32, seed)
}

fn hash_int4(value: i32) -> u32 {
    hash_bytes_uint32(value as u32)
}

fn hash_int4_extended(value: i32, seed: u64) -> u64 {
    hash_bytes_uint32_extended(value as u32, seed)
}

fn hash_int8_folded(value: i64) -> u32 {
    let mut lohalf = value as u32;
    let hihalf = (value >> 32) as u32;
    lohalf ^= if value >= 0 { hihalf } else { !hihalf };
    hash_bytes_uint32(lohalf)
}

fn hash_int8_extended_folded(value: i64, seed: u64) -> u64 {
    let mut lohalf = value as u32;
    let hihalf = (value >> 32) as u32;
    lohalf ^= if value >= 0 { hihalf } else { !hihalf };
    hash_bytes_uint32_extended(lohalf, seed)
}

fn hash_float4(value: f32) -> u32 {
    if value == 0.0 {
        return 0;
    }
    let mut key8 = f64::from(value);
    if key8.is_nan() {
        key8 = f64::from_bits(FLOAT8_NAN_BITS);
    }
    hash_bytes(&key8.to_ne_bytes())
}

fn hash_float4_extended(value: f32, seed: u64) -> u64 {
    if value == 0.0 {
        return seed;
    }
    let mut key8 = f64::from(value);
    if key8.is_nan() {
        key8 = f64::from_bits(FLOAT8_NAN_BITS);
    }
    hash_bytes_extended(&key8.to_ne_bytes(), seed)
}

fn hash_float8(value: f64) -> u32 {
    if value == 0.0 {
        return 0;
    }
    let key = if value.is_nan() {
        f64::from_bits(FLOAT8_NAN_BITS)
    } else {
        value
    };
    hash_bytes(&key.to_ne_bytes())
}

fn hash_float8_extended(value: f64, seed: u64) -> u64 {
    if value == 0.0 {
        return seed;
    }
    let key = if value.is_nan() {
        f64::from_bits(FLOAT8_NAN_BITS)
    } else {
        value
    };
    hash_bytes_extended(&key.to_ne_bytes(), seed)
}

fn hash_numeric_value(value: &rusty_types::numeric::Numeric) -> u32 {
    if value.sign().is_special() {
        return 0;
    }
    let digits = value.digits();
    let mut weight = i32::from(value.weight());
    let mut start = 0usize;
    while start < digits.len() && digits[start] == 0 {
        start += 1;
        weight -= 1;
    }
    if start == digits.len() {
        return u32::MAX;
    }
    let mut end = digits.len();
    while end > start && digits[end - 1] == 0 {
        end -= 1;
    }
    let mut bytes = Vec::with_capacity((end - start) * 2);
    for digit in &digits[start..end] {
        bytes.extend_from_slice(&digit.to_ne_bytes());
    }
    hash_bytes(&bytes) ^ (weight as u32)
}

fn hash_numeric_extended_value(value: &rusty_types::numeric::Numeric, seed: u64) -> u64 {
    if value.sign().is_special() {
        return seed;
    }
    let digits = value.digits();
    let mut weight = i32::from(value.weight());
    let mut start = 0usize;
    while start < digits.len() && digits[start] == 0 {
        start += 1;
        weight -= 1;
    }
    if start == digits.len() {
        return seed.wrapping_sub(1);
    }
    let mut end = digits.len();
    while end > start && digits[end - 1] == 0 {
        end -= 1;
    }
    let mut bytes = Vec::with_capacity((end - start) * 2);
    for digit in &digits[start..end] {
        bytes.extend_from_slice(&digit.to_ne_bytes());
    }
    hash_bytes_extended(&bytes, seed) ^ (i64::from(weight) as u64)
}

fn hash_name_str(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    hash_bytes(&bytes[..end])
}

fn hash_name_extended_str(text: &str, seed: u64) -> u64 {
    let bytes = text.as_bytes();
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    hash_bytes_extended(&bytes[..end], seed)
}

fn hash_bpchar_str(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        end -= 1;
    }
    hash_bytes(&bytes[..end])
}

fn hash_bpchar_extended_str(text: &str, seed: u64) -> u64 {
    let bytes = text.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        end -= 1;
    }
    hash_bytes_extended(&bytes[..end], seed)
}

fn hash_char_str(text: &str) -> u32 {
    let byte = text.as_bytes().first().copied().unwrap_or(0);
    hash_bytes_uint32(i32::from(byte as i8) as u32)
}

fn hash_char_extended_str(text: &str, seed: u64) -> u64 {
    let byte = text.as_bytes().first().copied().unwrap_or(0);
    hash_bytes_uint32_extended(i32::from(byte as i8) as u32, seed)
}

fn hash_inet_bytes(address: &Inet) -> Vec<u8> {
    let (family, octets): (u8, Vec<u8>) = match address.address() {
        std::net::IpAddr::V4(addr) => (2, addr.octets().to_vec()),
        std::net::IpAddr::V6(addr) => (3, addr.octets().to_vec()),
    };
    let mut bytes = Vec::with_capacity(octets.len() + 2);
    bytes.push(family);
    bytes.push(address.prefix());
    bytes.extend_from_slice(&octets);
    bytes
}

fn hash_tid_bytes(block: u32, offset: u16) -> [u8; 6] {
    let hi = (block >> 16) as u16;
    let lo = block as u16;
    let mut bytes = [0u8; 6];
    bytes[0..2].copy_from_slice(&hi.to_ne_bytes());
    bytes[2..4].copy_from_slice(&lo.to_ne_bytes());
    bytes[4..6].copy_from_slice(&offset.to_ne_bytes());
    bytes
}

fn hash_oidvector_bytes(values: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }
    bytes
}

fn hash_datum_32(value: &Datum) -> Result<u32, FuncError> {
    match value {
        Datum::Null => Ok(0),
        Datum::Bool(v) => Ok(hash_bytes_uint32(u32::from(*v))),
        Datum::Int2(v) => Ok(hash_int2(*v)),
        Datum::Int4(v) => Ok(hash_int4(*v)),
        Datum::Int8(v) => Ok(hash_int8_folded(*v)),
        Datum::Oid(v) => Ok(hash_bytes_uint32(*v)),
        Datum::Float4(v) => Ok(hash_float4(*v)),
        Datum::Float8(v) => Ok(hash_float8(*v)),
        Datum::Numeric(v) => Ok(hash_numeric_value(v)),
        Datum::Text(v) => Ok(hash_bytes(v.as_bytes())),
        Datum::Bytea(v) => Ok(hash_bytes(v)),
        Datum::Date(v) => Ok(hash_bytes_uint32(v.days() as u32)),
        Datum::Timestamp(v) => Ok(hash_int8_folded(v.micros())),
        Datum::TimestampTz(v) => Ok(hash_int8_folded(v.micros())),
        Datum::Inet(v) => Ok(hash_bytes(&hash_inet_bytes(v))),
        Datum::Cidr(v) => Ok(hash_bytes(&hash_inet_bytes(&Inet::from(*v)))),
        Datum::MacAddr(v) => Ok(hash_bytes(v.as_bytes())),
        Datum::MacAddr8(v) => Ok(hash_bytes(v.as_bytes())),
        Datum::Tid(v) => Ok(hash_bytes(&hash_tid_bytes(v.block, v.offset))),
        Datum::Xid(v) => Ok(hash_bytes_uint32(v.0)),
        Datum::Xid8(v) => Ok(hash_int8_folded(v.0 as i64)),
        Datum::Cid(v) => Ok(hash_bytes_uint32(v.0)),
        Datum::OidVector(v) => Ok(hash_bytes(&hash_oidvector_bytes(&v.0))),
        Datum::Enum { oid, .. } => Ok(hash_bytes_uint32(*oid)),
        Datum::Range(v) => hash_range_datum_32(v),
        Datum::Multirange(v) => hash_multirange_datum_32(v),
        Datum::Array(values) => {
            let mut result = 1u32;
            for element in values {
                let element_hash = hash_datum_32(element)?;
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(element_hash);
            }
            Ok(result)
        }
        other => Err(FuncError::InvalidArgument(format!(
            "could not identify a hash function for type {}",
            other.type_name()
        ))),
    }
}

fn hash_datum_64(value: &Datum, seed: u64) -> Result<u64, FuncError> {
    match value {
        Datum::Null => Ok(0),
        Datum::Bool(v) => Ok(hash_bytes_uint32_extended(u32::from(*v), seed)),
        Datum::Int2(v) => Ok(hash_int2_extended(*v, seed)),
        Datum::Int4(v) => Ok(hash_int4_extended(*v, seed)),
        Datum::Int8(v) => Ok(hash_int8_extended_folded(*v, seed)),
        Datum::Oid(v) => Ok(hash_bytes_uint32_extended(*v, seed)),
        Datum::Float4(v) => Ok(hash_float4_extended(*v, seed)),
        Datum::Float8(v) => Ok(hash_float8_extended(*v, seed)),
        Datum::Numeric(v) => Ok(hash_numeric_extended_value(v, seed)),
        Datum::Text(v) => Ok(hash_bytes_extended(v.as_bytes(), seed)),
        Datum::Bytea(v) => Ok(hash_bytes_extended(v, seed)),
        Datum::Date(v) => Ok(hash_bytes_uint32_extended(v.days() as u32, seed)),
        Datum::Timestamp(v) => Ok(hash_int8_extended_folded(v.micros(), seed)),
        Datum::TimestampTz(v) => Ok(hash_int8_extended_folded(v.micros(), seed)),
        Datum::Inet(v) => Ok(hash_bytes_extended(&hash_inet_bytes(v), seed)),
        Datum::Cidr(v) => Ok(hash_bytes_extended(&hash_inet_bytes(&Inet::from(*v)), seed)),
        Datum::MacAddr(v) => Ok(hash_bytes_extended(v.as_bytes(), seed)),
        Datum::MacAddr8(v) => Ok(hash_bytes_extended(v.as_bytes(), seed)),
        Datum::Tid(v) => Ok(hash_bytes_extended(
            &hash_tid_bytes(v.block, v.offset),
            seed,
        )),
        Datum::Xid(v) => Ok(hash_bytes_uint32_extended(v.0, seed)),
        Datum::Xid8(v) => Ok(hash_int8_extended_folded(v.0 as i64, seed)),
        Datum::Cid(v) => Ok(hash_bytes_uint32_extended(v.0, seed)),
        Datum::OidVector(v) => Ok(hash_bytes_extended(&hash_oidvector_bytes(&v.0), seed)),
        Datum::Enum { oid, .. } => Ok(hash_bytes_uint32_extended(*oid, seed)),
        Datum::Range(v) => hash_range_datum_64(v, seed),
        Datum::Multirange(v) => hash_multirange_datum_64(v, seed),
        Datum::Array(values) => {
            let mut result = 1u64;
            for element in values {
                let element_hash = hash_datum_64(element, seed)?;
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(element_hash);
            }
            Ok(result)
        }
        other => Err(FuncError::InvalidArgument(format!(
            "could not identify an extended hash function for type {}",
            other.type_name()
        ))),
    }
}

/// Extended 64-bit hash of one datum, used by hash partitioning.
pub(crate) fn hash_datum_extended(value: &Datum, seed: u64) -> Result<u64, FuncError> {
    hash_datum_64(value, seed)
}

// ---------------------------------------------------------------------------
// Range and multirange hashing
// ---------------------------------------------------------------------------

fn range_flags<T: Ord>(range: &Range<T>) -> u32 {
    if range.is_empty() {
        return RANGE_EMPTY;
    }
    let mut flags = 0u32;
    match range.lower {
        Bound::Included(_) => flags |= RANGE_LB_INC,
        Bound::Excluded(_) => {}
        Bound::Unbounded => flags |= RANGE_LB_INF,
    }
    match range.upper {
        Bound::Included(_) => flags |= RANGE_UB_INC,
        Bound::Excluded(_) => {}
        Bound::Unbounded => flags |= RANGE_UB_INF,
    }
    flags
}

fn hash_range_generic<T: Ord>(range: &Range<T>, hash: &impl Fn(&T) -> u32) -> u32 {
    let flags = range_flags(range);
    let has_lower = flags & (RANGE_EMPTY | RANGE_LB_INF) == 0;
    let has_upper = flags & (RANGE_EMPTY | RANGE_UB_INF) == 0;
    let lower_hash = if has_lower {
        range.lower.as_value().map_or(0, hash)
    } else {
        0
    };
    let upper_hash = if has_upper {
        range.upper.as_value().map_or(0, hash)
    } else {
        0
    };
    let result = hash_bytes_uint32(flags);
    let result = result ^ lower_hash;
    let result = result.rotate_left(1);
    result ^ upper_hash
}

fn hash_range_generic_extended<T: Ord>(
    range: &Range<T>,
    seed: u64,
    hash: &impl Fn(&T, u64) -> u64,
) -> u64 {
    let flags = range_flags(range);
    let has_lower = flags & (RANGE_EMPTY | RANGE_LB_INF) == 0;
    let has_upper = flags & (RANGE_EMPTY | RANGE_UB_INF) == 0;
    let lower_hash = if has_lower {
        range.lower.as_value().map_or(0, |value| hash(value, seed))
    } else {
        0
    };
    let upper_hash = if has_upper {
        range.upper.as_value().map_or(0, |value| hash(value, seed))
    } else {
        0
    };
    let result = hash_bytes_uint32_extended(flags, seed);
    let result = result ^ lower_hash;
    let result = rotate_high_and_low_32bits(result);
    result ^ upper_hash
}

fn hash_range_datum_32(range: &RangeDatum) -> Result<u32, FuncError> {
    match range {
        RangeDatum::Int4(r) => Ok(hash_range_generic(r, &|value| hash_int4(*value))),
        RangeDatum::Int8(r) => Ok(hash_range_generic(r, &|value| hash_int8_folded(*value))),
        RangeDatum::Numeric(r) => Ok(hash_range_generic(r, &hash_numeric_value)),
        RangeDatum::Date(r) => Ok(hash_range_generic(r, &|value| {
            hash_bytes_uint32(value.days() as u32)
        })),
        RangeDatum::Timestamp(r) => Ok(hash_range_generic(r, &|value| {
            hash_int8_folded(value.micros())
        })),
        RangeDatum::TimestampTz(r) => Ok(hash_range_generic(r, &|value| {
            hash_int8_folded(value.micros())
        })),
    }
}

fn hash_range_datum_64(range: &RangeDatum, seed: u64) -> Result<u64, FuncError> {
    match range {
        RangeDatum::Int4(r) => Ok(hash_range_generic_extended(r, seed, &|value, seed| {
            hash_int4_extended(*value, seed)
        })),
        RangeDatum::Int8(r) => Ok(hash_range_generic_extended(r, seed, &|value, seed| {
            hash_int8_extended_folded(*value, seed)
        })),
        RangeDatum::Numeric(r) => Ok(hash_range_generic_extended(
            r,
            seed,
            &hash_numeric_extended_value,
        )),
        RangeDatum::Date(r) => Ok(hash_range_generic_extended(r, seed, &|value, seed| {
            hash_bytes_uint32_extended(value.days() as u32, seed)
        })),
        RangeDatum::Timestamp(r) => Ok(hash_range_generic_extended(r, seed, &|value, seed| {
            hash_int8_extended_folded(value.micros(), seed)
        })),
        RangeDatum::TimestampTz(r) => Ok(hash_range_generic_extended(r, seed, &|value, seed| {
            hash_int8_extended_folded(value.micros(), seed)
        })),
    }
}

fn hash_multirange_datum_32(multirange: &MultirangeDatum) -> Result<u32, FuncError> {
    let mut result = 1u32;
    match multirange {
        MultirangeDatum::Int4(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic(range, &|value| hash_int4(*value));
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Int8(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic(range, &|value| hash_int8_folded(*value));
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Numeric(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic(range, &hash_numeric_value);
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Date(mr) => {
            for range in mr.ranges() {
                let range_hash =
                    hash_range_generic(range, &|value| hash_bytes_uint32(value.days() as u32));
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Timestamp(mr) => {
            for range in mr.ranges() {
                let range_hash =
                    hash_range_generic(range, &|value| hash_int8_folded(value.micros()));
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::TimestampTz(mr) => {
            for range in mr.ranges() {
                let range_hash =
                    hash_range_generic(range, &|value| hash_int8_folded(value.micros()));
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
    }
    Ok(result)
}

fn hash_multirange_datum_64(multirange: &MultirangeDatum, seed: u64) -> Result<u64, FuncError> {
    let mut result = 1u64;
    match multirange {
        MultirangeDatum::Int4(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic_extended(range, seed, &|value, seed| {
                    hash_int4_extended(*value, seed)
                });
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Int8(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic_extended(range, seed, &|value, seed| {
                    hash_int8_extended_folded(*value, seed)
                });
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Numeric(mr) => {
            for range in mr.ranges() {
                let range_hash =
                    hash_range_generic_extended(range, seed, &hash_numeric_extended_value);
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Date(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic_extended(range, seed, &|value, seed| {
                    hash_bytes_uint32_extended(value.days() as u32, seed)
                });
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::Timestamp(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic_extended(range, seed, &|value, seed| {
                    hash_int8_extended_folded(value.micros(), seed)
                });
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
        MultirangeDatum::TimestampTz(mr) => {
            for range in mr.ranges() {
                let range_hash = hash_range_generic_extended(range, seed, &|value, seed| {
                    hash_int8_extended_folded(value.micros(), seed)
                });
                result = result
                    .wrapping_shl(5)
                    .wrapping_sub(result)
                    .wrapping_add(range_hash);
            }
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// SQL-callable wrappers
// ---------------------------------------------------------------------------

fn arg<'a>(args: &'a [Datum], index: usize) -> Result<&'a Datum, FuncError> {
    args.get(index)
        .ok_or_else(|| FuncError::InvalidArgument(format!("missing argument {}", index + 1)))
}

fn seed_arg(args: &[Datum]) -> Result<u64, FuncError> {
    match arg(args, 1)? {
        Datum::Int8(seed) => Ok(*seed as u64),
        other => Err(FuncError::InvalidArgument(format!(
            "expected bigint, got {}",
            other.type_name()
        ))),
    }
}

macro_rules! hash_int_wrapper {
    ($name:ident, $ext_name:ident, $pattern:pat => $value:expr, $hash:ident, $hash_ext:ident) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            match arg(args, 0)? {
                $pattern => Ok(Datum::Int4($hash($value) as i32)),
                other => Err(FuncError::InvalidArgument(format!(
                    "expected hashable value, got {}",
                    other.type_name()
                ))),
            }
        }

        fn $ext_name(args: &[Datum]) -> Result<Datum, FuncError> {
            let seed = seed_arg(args)?;
            match arg(args, 0)? {
                $pattern => Ok(Datum::Int8($hash_ext($value, seed) as i64)),
                other => Err(FuncError::InvalidArgument(format!(
                    "expected hashable value, got {}",
                    other.type_name()
                ))),
            }
        }
    };
}

hash_int_wrapper!(
    hashint2,
    hashint2extended,
    Datum::Int2(value) => *value,
    hash_int2,
    hash_int2_extended
);
hash_int_wrapper!(
    hashint4,
    hashint4extended,
    Datum::Int4(value) => *value,
    hash_int4,
    hash_int4_extended
);
hash_int_wrapper!(
    hashint8,
    hashint8extended,
    Datum::Int8(value) => *value,
    hash_int8_folded,
    hash_int8_extended_folded
);

fn hashoid(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Oid(value) => Ok(Datum::Int4(hash_bytes_uint32(*value) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected oid, got {}",
            other.type_name()
        ))),
    }
}

fn hashoidextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Oid(value) => Ok(Datum::Int8(hash_bytes_uint32_extended(*value, seed) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected oid, got {}",
            other.type_name()
        ))),
    }
}

fn text_arg<'a>(args: &'a [Datum], index: usize) -> Result<&'a str, FuncError> {
    match arg(args, index)? {
        Datum::Text(value) => Ok(value),
        other => Err(FuncError::InvalidArgument(format!(
            "expected text, got {}",
            other.type_name()
        ))),
    }
}

fn hashchar(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(hash_char_str(text_arg(args, 0)?) as i32))
}

fn hashcharextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_char_extended_str(text_arg(args, 0)?, seed) as i64,
    ))
}

fn hashbool(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Bool(value) => Ok(Datum::Int4(hash_bytes_uint32(u32::from(*value)) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

fn hashboolextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Bool(value) => Ok(Datum::Int8(
            hash_bytes_uint32_extended(u32::from(*value), seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

hash_int_wrapper!(
    hashxid,
    hashxidextended,
    Datum::Xid(value) => value.0,
    hash_bytes_uint32,
    hash_bytes_uint32_extended
);
hash_int_wrapper!(
    hashcid,
    hashcidextended,
    Datum::Cid(value) => value.0,
    hash_bytes_uint32,
    hash_bytes_uint32_extended
);

fn hashxid8(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Xid8(value) => Ok(Datum::Int4(hash_int8_folded(value.0 as i64) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected xid8, got {}",
            other.type_name()
        ))),
    }
}

fn hashxid8extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Xid8(value) => Ok(Datum::Int8(
            hash_int8_extended_folded(value.0 as i64, seed) as i64
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected xid8, got {}",
            other.type_name()
        ))),
    }
}

fn hashtid(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Tid(value) => Ok(Datum::Int4(
            hash_bytes(&hash_tid_bytes(value.block, value.offset)) as i32,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected tid, got {}",
            other.type_name()
        ))),
    }
}

fn hashtidextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Tid(value) => Ok(Datum::Int8(hash_bytes_extended(
            &hash_tid_bytes(value.block, value.offset),
            seed,
        ) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected tid, got {}",
            other.type_name()
        ))),
    }
}

fn hashoidvector(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::OidVector(value) => Ok(Datum::Int4(
            hash_bytes(&hash_oidvector_bytes(&value.0)) as i32
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected oidvector, got {}",
            other.type_name()
        ))),
    }
}

fn hashoidvectorextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::OidVector(value) => Ok(Datum::Int8(hash_bytes_extended(
            &hash_oidvector_bytes(&value.0),
            seed,
        ) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected oidvector, got {}",
            other.type_name()
        ))),
    }
}

fn hashfloat4(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Float4(value) => Ok(Datum::Int4(hash_float4(*value) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected real, got {}",
            other.type_name()
        ))),
    }
}

fn hashfloat4extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Float4(value) => Ok(Datum::Int8(hash_float4_extended(*value, seed) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected real, got {}",
            other.type_name()
        ))),
    }
}

fn hashfloat8(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Float8(value) => Ok(Datum::Int4(hash_float8(*value) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected double precision, got {}",
            other.type_name()
        ))),
    }
}

fn hashfloat8extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Float8(value) => Ok(Datum::Int8(hash_float8_extended(*value, seed) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected double precision, got {}",
            other.type_name()
        ))),
    }
}

fn hash_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Numeric(value) => Ok(Datum::Int4(hash_numeric_value(value) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected numeric, got {}",
            other.type_name()
        ))),
    }
}

fn hash_numeric_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Numeric(value) => Ok(Datum::Int8(hash_numeric_extended_value(value, seed) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected numeric, got {}",
            other.type_name()
        ))),
    }
}

fn hashtext(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(hash_bytes(text_arg(args, 0)?.as_bytes()) as i32))
}

fn hashtextextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_bytes_extended(text_arg(args, 0)?.as_bytes(), seed) as i64,
    ))
}

fn hashname(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(hash_name_str(text_arg(args, 0)?) as i32))
}

fn hashnameextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_name_extended_str(text_arg(args, 0)?, seed) as i64,
    ))
}

fn hashbpchar(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(hash_bpchar_str(text_arg(args, 0)?) as i32))
}

fn hashbpcharextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_bpchar_extended_str(text_arg(args, 0)?, seed) as i64,
    ))
}

fn hashbytea(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Bytea(value) => Ok(Datum::Int4(hash_bytes(value) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected bytea, got {}",
            other.type_name()
        ))),
    }
}

fn hashbyteaextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Bytea(value) => Ok(Datum::Int8(hash_bytes_extended(value, seed) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected bytea, got {}",
            other.type_name()
        ))),
    }
}

fn varlena_bytes(value: &Datum) -> Result<&[u8], FuncError> {
    match value {
        Datum::Bytea(bytes) => Ok(bytes),
        Datum::Text(text) => Ok(text.as_bytes()),
        other => Err(FuncError::InvalidArgument(format!(
            "expected varlena value, got {}",
            other.type_name()
        ))),
    }
}

fn hashvarlena(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(hash_bytes(varlena_bytes(arg(args, 0)?)?) as i32))
}

fn hashvarlenaextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_bytes_extended(varlena_bytes(arg(args, 0)?)?, seed) as i64,
    ))
}

fn hashdate(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Date(value) => Ok(Datum::Int4(hash_bytes_uint32(value.days() as u32) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected date, got {}",
            other.type_name()
        ))),
    }
}

fn hashdateextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Date(value) => Ok(Datum::Int8(
            hash_bytes_uint32_extended(value.days() as u32, seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected date, got {}",
            other.type_name()
        ))),
    }
}

/// `time_hash(time)`: PostgreSQL hashes `TimeADT` with `hashint8`.
fn time_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Time(value) => Ok(Datum::Int4(hash_int8_folded(value.micros()) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected time, got {}",
            other.type_name()
        ))),
    }
}

/// `time_hash_extended(time, bigint)`.
fn time_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Time(value) => Ok(Datum::Int8(
            hash_int8_extended_folded(value.micros(), seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected time, got {}",
            other.type_name()
        ))),
    }
}

/// `timetz_hash(timetz)`: XOR of the time hash and the zone hash.
fn timetz_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::TimeTz(value) => {
            let time = hash_int8_folded(value.micros());
            let zone = hash_bytes_uint32(value.offset_seconds() as u32);
            Ok(Datum::Int4((time ^ zone) as i32))
        }
        other => Err(FuncError::InvalidArgument(format!(
            "expected time with time zone, got {}",
            other.type_name()
        ))),
    }
}

/// `timetz_hash_extended(timetz, bigint)`.
fn timetz_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::TimeTz(value) => {
            let time = hash_int8_extended_folded(value.micros(), seed);
            let zone = hash_bytes_uint32_extended(value.offset_seconds() as u32, seed);
            Ok(Datum::Int8((time ^ zone) as i64))
        }
        other => Err(FuncError::InvalidArgument(format!(
            "expected time with time zone, got {}",
            other.type_name()
        ))),
    }
}

/// `timestamp_hash(timestamp)`.
fn timestamp_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Timestamp(value) => Ok(Datum::Int4(hash_int8_folded(value.micros()) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timestamp, got {}",
            other.type_name()
        ))),
    }
}

/// `timestamp_hash_extended(timestamp, bigint)`.
fn timestamp_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Timestamp(value) => Ok(Datum::Int8(
            hash_int8_extended_folded(value.micros(), seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timestamp, got {}",
            other.type_name()
        ))),
    }
}

/// `timestamptz_hash(timestamptz)`.
fn timestamptz_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::TimestampTz(value) => Ok(Datum::Int4(hash_int8_folded(value.micros()) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timestamp with time zone, got {}",
            other.type_name()
        ))),
    }
}

/// `timestamptz_hash_extended(timestamptz, bigint)`.
fn timestamptz_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::TimestampTz(value) => Ok(Datum::Int8(
            hash_int8_extended_folded(value.micros(), seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected timestamp with time zone, got {}",
            other.type_name()
        ))),
    }
}

/// Computes PostgreSQL's `interval_cmp_value` low 64 bits.
fn interval_cmp_micros(value: &rusty_types::datetime::Interval) -> i64 {
    const USECS_PER_DAY: i128 = 86_400_000_000;
    let days = i128::from(value.months) * 30 + i128::from(value.days);
    let span = days * USECS_PER_DAY + i128::from(value.micros);
    span as i64
}

/// `interval_hash(interval)`.
fn interval_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Interval(value) => Ok(Datum::Int4(
            hash_int8_folded(interval_cmp_micros(value)) as i32,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected interval, got {}",
            other.type_name()
        ))),
    }
}

/// `interval_hash_extended(interval, bigint)`.
fn interval_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Interval(value) => Ok(Datum::Int8(
            hash_int8_extended_folded(interval_cmp_micros(value), seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected interval, got {}",
            other.type_name()
        ))),
    }
}

/// `uuid_hash(uuid)`.
fn uuid_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Uuid(value) => Ok(Datum::Int4(hash_bytes(value.as_bytes()) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected uuid, got {}",
            other.type_name()
        ))),
    }
}

/// `uuid_hash_extended(uuid, bigint)`.
fn uuid_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Uuid(value) => Ok(Datum::Int8(
            hash_bytes_extended(value.as_bytes(), seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected uuid, got {}",
            other.type_name()
        ))),
    }
}

/// `pg_lsn_hash(pg_lsn)`.
fn pg_lsn_hash(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::PgLsn(value) => Ok(Datum::Int4(hash_int8_folded(value.0 as i64) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected pg_lsn, got {}",
            other.type_name()
        ))),
    }
}

/// `pg_lsn_hash_extended(pg_lsn, bigint)`.
fn pg_lsn_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::PgLsn(value) => Ok(Datum::Int8(
            hash_int8_extended_folded(value.0 as i64, seed) as i64,
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected pg_lsn, got {}",
            other.type_name()
        ))),
    }
}

/// PostgreSQL's `jsonb_hash_extended`: walks the canonical jsonb tree with
/// the same rotation/flag combination as `src/backend/utils/adt/jsonb_op.c`.
fn jsonb_hash_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    let value = match arg(args, 0)? {
        Datum::Jsonb(text) | Datum::Json(text) => Jsonb::parse(text).map_err(|_| {
            FuncError::InvalidArgument(format!("invalid input syntax for type json: \"{text}\""))
        })?,
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "expected jsonb, got {}",
                other.type_name()
            )));
        }
    };
    let root = value.as_value();
    let result = match root {
        JsonValue::Array(items) if items.is_empty() => seed,
        JsonValue::Object(entries) if entries.is_empty() => seed,
        JsonValue::Array(_) | JsonValue::Object(_) => {
            let mut hash = 0u64;
            hash_jsonb_container_extended(root, seed, &mut hash)?;
            hash
        }
        scalar_value => {
            let hash = JSONB_FLAG_ARRAY_EXTENDED;
            let scalar_hash = jsonb_scalar_hash_value_extended(scalar_value, seed)?;
            rotate_high_and_low_32bits(hash) ^ scalar_hash
        }
    };
    Ok(Datum::Int8(result as i64))
}

/// PostgreSQL `JB_FARRAY` repeated in both 32-bit halves.
const JSONB_FLAG_ARRAY_EXTENDED: u64 = 0x4000_0000_4000_0000;
/// PostgreSQL `JB_FOBJECT` repeated in both 32-bit halves.
const JSONB_FLAG_OBJECT_EXTENDED: u64 = 0x2000_0000_2000_0000;

/// Walks one JSONB container, mixing its scalar children into `hash`.
fn hash_jsonb_container_extended(
    value: &JsonValue,
    seed: u64,
    hash: &mut u64,
) -> Result<(), FuncError> {
    match value {
        JsonValue::Array(items) => {
            *hash ^= JSONB_FLAG_ARRAY_EXTENDED;
            for item in items {
                hash_jsonb_value_extended(item, seed, hash)?;
            }
        }
        JsonValue::Object(entries) => {
            *hash ^= JSONB_FLAG_OBJECT_EXTENDED;
            for (key, item) in entries {
                let key_hash = hash_bytes_extended(key.as_bytes(), seed);
                *hash = rotate_high_and_low_32bits(*hash) ^ key_hash;
                hash_jsonb_value_extended(item, seed, hash)?;
            }
        }
        scalar_value => {
            hash_jsonb_scalar_extended(scalar_value, seed, hash)?;
        }
    }
    Ok(())
}

/// Hashes one JSONB value, recursing into containers.
fn hash_jsonb_value_extended(
    value: &JsonValue,
    seed: u64,
    hash: &mut u64,
) -> Result<(), FuncError> {
    match value {
        JsonValue::Array(_) | JsonValue::Object(_) => {
            hash_jsonb_container_extended(value, seed, hash)
        }
        scalar_value => hash_jsonb_scalar_extended(scalar_value, seed, hash),
    }
}

/// Mixes one scalar JSONB value into `hash` using PostgreSQL's rotation and
/// extended scalar hashing.
fn hash_jsonb_scalar_extended(
    value: &JsonValue,
    seed: u64,
    hash: &mut u64,
) -> Result<(), FuncError> {
    let scalar_hash = jsonb_scalar_hash_value_extended(value, seed)?;
    *hash = rotate_high_and_low_32bits(*hash) ^ scalar_hash;
    Ok(())
}

/// Computes the extended hash of one JSONB scalar value.
fn jsonb_scalar_hash_value_extended(value: &JsonValue, seed: u64) -> Result<u64, FuncError> {
    match value {
        JsonValue::Null => Ok(seed.wrapping_add(0x01)),
        JsonValue::Bool(flag) => {
            if seed != 0 {
                Ok(hash_bytes_uint32_extended(u32::from(*flag), seed))
            } else if *flag {
                Ok(0x02)
            } else {
                Ok(0x04)
            }
        }
        JsonValue::Number(text) => {
            let numeric = rusty_types::numeric::Numeric::parse(text)
                .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
            Ok(hash_numeric_extended_value(&numeric, seed))
        }
        JsonValue::String(text) => Ok(hash_bytes_extended(text.as_bytes(), seed)),
        JsonValue::Array(_) | JsonValue::Object(_) => Err(FuncError::InvalidArgument(
            "unexpected container in jsonb scalar hash".into(),
        )),
    }
}

fn inet_arg<'a>(args: &'a [Datum], index: usize) -> Result<Inet, FuncError> {
    match arg(args, index)? {
        Datum::Inet(value) => Ok(*value),
        Datum::Cidr(value) => Ok(Inet::from(*value)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected inet, got {}",
            other.type_name()
        ))),
    }
}

fn hashinet(args: &[Datum]) -> Result<Datum, FuncError> {
    let address = inet_arg(args, 0)?;
    Ok(Datum::Int4(hash_bytes(&hash_inet_bytes(&address)) as i32))
}

fn hashinetextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    let address = inet_arg(args, 0)?;
    Ok(Datum::Int8(
        hash_bytes_extended(&hash_inet_bytes(&address), seed) as i64,
    ))
}

fn hashmacaddr(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::MacAddr(value) => Ok(Datum::Int4(hash_bytes(value.as_bytes()) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected macaddr, got {}",
            other.type_name()
        ))),
    }
}

fn hashmacaddrextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::MacAddr(value) => Ok(Datum::Int8(
            hash_bytes_extended(value.as_bytes(), seed) as i64
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected macaddr, got {}",
            other.type_name()
        ))),
    }
}

fn hashmacaddr8(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::MacAddr8(value) => Ok(Datum::Int4(hash_bytes(value.as_bytes()) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected macaddr8, got {}",
            other.type_name()
        ))),
    }
}

fn hashmacaddr8extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::MacAddr8(value) => Ok(Datum::Int8(
            hash_bytes_extended(value.as_bytes(), seed) as i64
        )),
        other => Err(FuncError::InvalidArgument(format!(
            "expected macaddr8, got {}",
            other.type_name()
        ))),
    }
}

fn array_arg(args: &[Datum]) -> Result<&[Datum], FuncError> {
    match arg(args, 0)? {
        Datum::Array(values) => Ok(values),
        other => Err(FuncError::InvalidArgument(format!(
            "expected array, got {}",
            other.type_name()
        ))),
    }
}

fn hash_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let values = array_arg(args)?;
    let mut result = 1u32;
    for element in values {
        let element_hash = hash_datum_32(element)?;
        result = result
            .wrapping_shl(5)
            .wrapping_sub(result)
            .wrapping_add(element_hash);
    }
    Ok(Datum::Int4(result as i32))
}

fn hash_array_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    let values = array_arg(args)?;
    let mut result = 1u64;
    for element in values {
        let element_hash = hash_datum_64(element, seed)?;
        result = result
            .wrapping_shl(5)
            .wrapping_sub(result)
            .wrapping_add(element_hash);
    }
    Ok(Datum::Int8(result as i64))
}

fn range_arg(args: &[Datum]) -> Result<&RangeDatum, FuncError> {
    match arg(args, 0)? {
        Datum::Range(value) => Ok(value),
        other => Err(FuncError::InvalidArgument(format!(
            "expected range, got {}",
            other.type_name()
        ))),
    }
}

fn hash_range(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(hash_range_datum_32(range_arg(args)?)? as i32))
}

fn hash_range_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_range_datum_64(range_arg(args)?, seed)? as i64
    ))
}

fn multirange_arg(args: &[Datum]) -> Result<&MultirangeDatum, FuncError> {
    match arg(args, 0)? {
        Datum::Multirange(value) => Ok(value),
        other => Err(FuncError::InvalidArgument(format!(
            "expected multirange, got {}",
            other.type_name()
        ))),
    }
}

fn hash_multirange(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(
        hash_multirange_datum_32(multirange_arg(args)?)? as i32,
    ))
}

fn hash_multirange_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    Ok(Datum::Int8(
        hash_multirange_datum_64(multirange_arg(args)?, seed)? as i64,
    ))
}

fn hashenum(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0)? {
        Datum::Enum { oid, .. } => Ok(Datum::Int4(hash_bytes_uint32(*oid) as i32)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected enum, got {}",
            other.type_name()
        ))),
    }
}

fn hashenumextended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    match arg(args, 0)? {
        Datum::Enum { oid, .. } => Ok(Datum::Int8(hash_bytes_uint32_extended(*oid, seed) as i64)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected enum, got {}",
            other.type_name()
        ))),
    }
}

/// `hash_record(record)`: hashes each field and combines with PostgreSQL's
/// `(result << 5) - result + element_hash` loop.
fn hash_record(args: &[Datum]) -> Result<Datum, FuncError> {
    let fields = record_fields(arg(args, 0)?)?;
    let mut result = 0u32;
    for field in fields {
        let element_hash = match field {
            RecordValue::Null => 0,
            RecordValue::Typed(datum) => hash_datum_32(&datum)?,
            RecordValue::Text(text) => hash_bytes(text.as_bytes()),
        };
        result = result
            .wrapping_shl(5)
            .wrapping_sub(result)
            .wrapping_add(element_hash);
    }
    Ok(Datum::Int4(result as i32))
}

/// `hash_record_extended(record, int8)`.
fn hash_record_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    let fields = record_fields(arg(args, 0)?)?;
    let mut result = 0u64;
    for field in fields {
        let element_hash = match field {
            RecordValue::Null => 0,
            RecordValue::Typed(datum) => hash_datum_64(&datum, seed)?,
            RecordValue::Text(text) => hash_bytes_extended(text.as_bytes(), seed),
        };
        result = result
            .wrapping_shl(5)
            .wrapping_sub(result)
            .wrapping_add(element_hash);
    }
    Ok(Datum::Int8(result as i64))
}

/// Resolves the role OID stored in an `aclitem` text for hashing.
fn aclitem_role_oid(name: &str) -> u32 {
    let name = name.trim();
    if name.is_empty() {
        return 0;
    }
    if name.eq_ignore_ascii_case("postgres") {
        return 10;
    }
    if name.eq_ignore_ascii_case("pg_database_owner") {
        return 6171;
    }
    match name.parse::<u32>() {
        Ok(oid) => oid,
        Err(_) => hash_bytes(name.as_bytes()),
    }
}

/// Computes PostgreSQL's `uint32` ACL privilege bitmask for a parsed item.
fn aclitem_privilege_bits(item: &AclItem) -> u32 {
    let mut bits = 0u32;
    for &(character, _grant_option) in &item.privileges {
        bits |= match character {
            'a' => 1 << 0,
            'r' => 1 << 1,
            'w' => 1 << 2,
            'd' => 1 << 3,
            'D' => 1 << 4,
            'x' => 1 << 5,
            't' => 1 << 6,
            'X' => 1 << 7,
            'U' => 1 << 8,
            'C' => 1 << 9,
            'T' => 1 << 10,
            'c' => 1 << 11,
            's' => 1 << 12,
            'A' => 1 << 13,
            'm' => 1 << 14,
            _ => 0,
        };
    }
    bits
}

/// Computes PostgreSQL's `hash_aclitem` sum: privilege bits plus grantee and
/// grantor OIDs, truncated to 32 bits.
fn aclitem_hash_sum(item: &AclItem) -> u32 {
    aclitem_privilege_bits(item)
        .wrapping_add(aclitem_role_oid(&item.grantee))
        .wrapping_add(aclitem_role_oid(&item.grantor))
}

/// `hash_aclitem(aclitem)`.
fn hash_aclitem(args: &[Datum]) -> Result<Datum, FuncError> {
    let item = parse_acl_item(text_arg(args, 0)?)?;
    Ok(Datum::Int4(aclitem_hash_sum(&item) as i32))
}

/// `hash_aclitem_extended(aclitem, int8)`.
fn hash_aclitem_extended(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = seed_arg(args)?;
    let item = parse_acl_item(text_arg(args, 0)?)?;
    let sum = aclitem_hash_sum(&item);
    let result = if seed == 0 {
        u64::from(sum)
    } else {
        hash_bytes_uint32_extended(sum, seed)
    };
    Ok(Datum::Int8(result as i64))
}

const _: [ScalarFn; 0] = [];
