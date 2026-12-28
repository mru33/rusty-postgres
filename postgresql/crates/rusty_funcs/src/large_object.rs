//! Large object (`lo_*`) functions.
//!
//! Large objects are kept in a process-memory store rather than in the
//! `pg_largeobject` catalog: the function registry has no catalog or storage
//! access, so objects live only for the lifetime of the process and are not
//! persisted in `pg_largeobject`. OIDs are allocated starting at `16384`
//! (PostgreSQL's first user large-object OID), and descriptors are allocated
//! starting at `0`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BYTEA, OID_INT4, OID_INT8, OID_OID, OID_TEXT, OID_VOID};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::registry::Registry;

/// The first OID allocated for a new large object.
const FIRST_LARGE_OBJECT_OID: u32 = 16_384;

/// Next candidate large object OID.
static NEXT_OID: AtomicU32 = AtomicU32::new(FIRST_LARGE_OBJECT_OID);

/// The in-process large object store, keyed by OID.
static OBJECTS: LazyLock<Mutex<BTreeMap<u32, Vec<u8>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// An open large object descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Descriptor {
    /// The OID of the large object.
    oid: u32,
    /// The current read/write position in bytes.
    position: usize,
}

/// Open large object descriptors, keyed by file descriptor.
static DESCRIPTORS: LazyLock<Mutex<BTreeMap<i32, Descriptor>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Registers the PostgreSQL large object functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for (name, args, ret, function) in [
        (
            "lo_from_bytea",
            &[OID_OID, OID_BYTEA][..],
            OID_OID,
            lo_from_bytea as ScalarFn,
        ),
        ("lo_put", &[OID_OID, OID_INT8, OID_BYTEA], OID_VOID, lo_put),
        ("lo_get", &[OID_OID], OID_BYTEA, lo_get),
        (
            "lo_get",
            &[OID_OID, OID_INT8, OID_INT4],
            OID_BYTEA,
            lo_get_fragment,
        ),
        ("lo_create", &[OID_OID], OID_OID, lo_create),
        ("lo_creat", &[OID_INT4], OID_OID, lo_creat),
        ("lo_unlink", &[OID_OID], OID_INT4, lo_unlink),
        ("lo_open", &[OID_OID, OID_INT4], OID_INT4, lo_open),
        ("lo_close", &[OID_INT4], OID_INT4, lo_close),
        (
            "lo_lseek",
            &[OID_INT4, OID_INT4, OID_INT4],
            OID_INT4,
            lo_lseek,
        ),
        (
            "lo_lseek64",
            &[OID_INT4, OID_INT8, OID_INT4],
            OID_INT8,
            lo_lseek64,
        ),
        ("lo_tell", &[OID_INT4], OID_INT4, lo_tell),
        ("lo_tell64", &[OID_INT4], OID_INT8, lo_tell64),
        (
            "lo_truncate",
            &[OID_INT4, OID_INT4],
            OID_INT4,
            lo_truncate,
        ),
        (
            "lo_truncate64",
            &[OID_INT4, OID_INT8],
            OID_INT4,
            lo_truncate64,
        ),
        ("loread", &[OID_INT4, OID_INT4], OID_BYTEA, loread),
        ("lowrite", &[OID_INT4, OID_BYTEA], OID_INT4, lowrite),
        ("lo_import", &[OID_TEXT], OID_OID, lo_import),
        ("lo_import", &[OID_TEXT, OID_OID], OID_OID, lo_import_with_oid),
        ("lo_export", &[OID_OID, OID_TEXT], OID_INT4, lo_export),
    ] {
        registry.register_builtin(
            name,
            args,
            ret,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(function),
        )?;
    }
    Ok(())
}

/// Locks the large object store, recovering from a poisoned mutex.
fn objects() -> MutexGuard<'static, BTreeMap<u32, Vec<u8>>> {
    OBJECTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Locks the descriptor table, recovering from a poisoned mutex.
fn descriptors() -> MutexGuard<'static, BTreeMap<i32, Descriptor>> {
    DESCRIPTORS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Builds the standard missing-large-object error (`42704`).
fn missing_object(oid: u32) -> FuncError {
    FuncError::Runtime {
        sqlstate: "42704",
        message: format!("large object {oid} does not exist"),
    }
}

/// Builds the standard invalid-descriptor error (`42704`).
fn invalid_descriptor(fd: i32) -> FuncError {
    FuncError::Runtime {
        sqlstate: "42704",
        message: format!("invalid large-object descriptor: {fd}"),
    }
}

/// Builds an invalid-parameter error (`22023`).
fn invalid_parameter(message: impl Into<String>) -> FuncError {
    FuncError::Runtime {
        sqlstate: "22023",
        message: message.into(),
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Extracts an `oid` argument.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::RegClass(value)) => Ok(value.0),
        Some(Datum::Int2(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        other => Err(wrong_type("oid", other)),
    }
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        Some(Datum::Int2(value)) => Ok(i32::from(*value)),
        Some(Datum::Int8(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts an `int8` argument.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(i64::from(*value)),
        Some(Datum::Int2(value)) => Ok(i64::from(*value)),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Extracts a `bytea` argument.
fn bytea_arg(args: &[Datum], index: usize) -> Result<Vec<u8>, FuncError> {
    match args.get(index) {
        Some(Datum::Bytea(value)) => Ok(value.clone()),
        other => Err(wrong_type("bytea", other)),
    }
}

/// Extracts a `text` argument.
fn text_arg(args: &[Datum], index: usize) -> Result<String, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.clone()),
        other => Err(wrong_type("text", other)),
    }
}

/// Allocates the next unused large object OID.
fn allocate_oid(objects: &BTreeMap<u32, Vec<u8>>) -> Result<u32, FuncError> {
    let mut candidate = NEXT_OID.load(Ordering::Relaxed);
    while objects.contains_key(&candidate) {
        candidate = candidate.checked_add(1).ok_or(FuncError::Overflow)?;
    }
    NEXT_OID.store(
        candidate.checked_add(1).unwrap_or(candidate),
        Ordering::Relaxed,
    );
    Ok(candidate)
}

/// Stores `data` under `loid`, allocating a fresh OID when `loid` is zero.
///
/// A non-zero `loid` creates or replaces that object.
fn store_object(loid: u32, data: Vec<u8>) -> Result<u32, FuncError> {
    let mut objects = objects();
    let target = if loid == 0 {
        allocate_oid(&objects)?
    } else {
        loid
    };
    objects.insert(target, data);
    Ok(target)
}

/// Returns the first unused descriptor number starting at zero.
fn free_descriptor(descriptors: &BTreeMap<i32, Descriptor>) -> Result<i32, FuncError> {
    let mut candidate = 0i32;
    while descriptors.contains_key(&candidate) {
        candidate = candidate.checked_add(1).ok_or(FuncError::Overflow)?;
    }
    Ok(candidate)
}

/// Runs `function` with mutable access to descriptor `fd`.
fn with_descriptor<T>(
    fd: i32,
    function: impl FnOnce(&mut Descriptor) -> Result<T, FuncError>,
) -> Result<T, FuncError> {
    let mut descriptors = descriptors();
    let descriptor = descriptors
        .get_mut(&fd)
        .ok_or_else(|| invalid_descriptor(fd))?;
    function(descriptor)
}

/// Writes `data` into `object` at `offset`, zero-filling any gap.
fn write_at(object: &mut Vec<u8>, offset: usize, data: &[u8]) -> Result<(), FuncError> {
    if data.is_empty() {
        return Ok(());
    }
    let end = offset.checked_add(data.len()).ok_or(FuncError::Overflow)?;
    if end > object.len() {
        object.resize(end, 0);
    }
    object[offset..end].copy_from_slice(data);
    Ok(())
}

/// `lo_from_bytea(loid oid, data bytea) -> oid`.
fn lo_from_bytea(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let data = bytea_arg(args, 1)?;
    store_object(loid, data).map(Datum::Oid)
}

/// `lo_create(loid oid) -> oid`.
fn lo_create(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    store_object(loid, Vec::new()).map(Datum::Oid)
}

/// `lo_creat(mode int4) -> oid`.
fn lo_creat(args: &[Datum]) -> Result<Datum, FuncError> {
    let _mode = int4_arg(args, 0)?;
    store_object(0, Vec::new()).map(Datum::Oid)
}

/// `lo_put(loid oid, offset int8, data bytea) -> void`.
fn lo_put(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let data = bytea_arg(args, 2)?;
    if offset < 0 {
        return Err(invalid_parameter(format!(
            "invalid large object seek target: {offset}"
        )));
    }
    let offset = usize::try_from(offset).map_err(|_| FuncError::Overflow)?;
    let mut objects = objects();
    let object = objects
        .get_mut(&loid)
        .ok_or_else(|| missing_object(loid))?;
    write_at(object, offset, &data)?;
    Ok(Datum::Null)
}

/// Reads `[offset, offset + length)` from `data`.
fn read_fragment(
    data: &[u8],
    offset: i64,
    length: Option<i32>,
) -> Result<Vec<u8>, FuncError> {
    if offset < 0 {
        return Err(invalid_parameter(format!(
            "invalid large object seek target: {offset}"
        )));
    }
    let offset = usize::try_from(offset).map_err(|_| FuncError::Overflow)?;
    if offset >= data.len() {
        return Ok(Vec::new());
    }
    let available = data.len() - offset;
    let count = match length {
        Some(length) => {
            if length < 0 {
                return Err(invalid_parameter("requested length cannot be negative"));
            }
            (length as usize).min(available)
        }
        None => available,
    };
    Ok(data[offset..offset + count].to_vec())
}

/// `lo_get(loid oid) -> bytea`.
fn lo_get(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let objects = objects();
    let data = objects.get(&loid).ok_or_else(|| missing_object(loid))?;
    read_fragment(data, 0, None).map(Datum::Bytea)
}

/// `lo_get(loid oid, offset int8, length int4) -> bytea`.
fn lo_get_fragment(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let length = int4_arg(args, 2)?;
    if length < 0 {
        return Err(invalid_parameter("requested length cannot be negative"));
    }
    let objects = objects();
    let data = objects.get(&loid).ok_or_else(|| missing_object(loid))?;
    read_fragment(data, offset, Some(length)).map(Datum::Bytea)
}

/// `lo_unlink(loid oid) -> int4`.
fn lo_unlink(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let mut objects = objects();
    if objects.remove(&loid).is_none() {
        return Err(missing_object(loid));
    }
    Ok(Datum::Int4(1))
}

/// `lo_open(loid oid, mode int4) -> int4`.
fn lo_open(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let _mode = int4_arg(args, 1)?;
    {
        let objects = objects();
        if !objects.contains_key(&loid) {
            return Err(missing_object(loid));
        }
    }
    let mut descriptors = descriptors();
    let fd = free_descriptor(&descriptors)?;
    descriptors.insert(
        fd,
        Descriptor {
            oid: loid,
            position: 0,
        },
    );
    Ok(Datum::Int4(fd))
}

/// `lo_close(fd int4) -> int4`.
fn lo_close(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let mut descriptors = descriptors();
    if descriptors.remove(&fd).is_none() {
        return Err(invalid_descriptor(fd));
    }
    Ok(Datum::Int4(0))
}

/// Seeks descriptor `fd`, returning the new position.
fn seek_descriptor(fd: i32, offset: i64, whence: i32) -> Result<u64, FuncError> {
    with_descriptor(fd, |descriptor| {
        let size = {
            let objects = objects();
            objects
                .get(&descriptor.oid)
                .ok_or_else(|| missing_object(descriptor.oid))?
                .len()
        };
        let base: i128 = match whence {
            0 => 0,
            1 => descriptor.position as i128,
            2 => size as i128,
            _ => {
                return Err(invalid_parameter(format!(
                    "invalid whence setting: {whence}"
                )));
            }
        };
        let target = base + i128::from(offset);
        if target < 0 {
            return Err(invalid_parameter(format!(
                "invalid large object seek target: {target}"
            )));
        }
        let target = usize::try_from(target).map_err(|_| FuncError::Overflow)?;
        descriptor.position = target;
        u64::try_from(target).map_err(|_| FuncError::Overflow)
    })
}

/// `lo_lseek(fd int4, offset int4, whence int4) -> int4`.
fn lo_lseek(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let offset = i64::from(int4_arg(args, 1)?);
    let whence = int4_arg(args, 2)?;
    let position = seek_descriptor(fd, offset, whence)?;
    i32::try_from(position).map(Datum::Int4).map_err(|_| FuncError::Runtime {
        sqlstate: "22003",
        message: format!("lo_lseek result out of range for large-object descriptor {fd}"),
    })
}

/// `lo_lseek64(fd int4, offset int8, whence int4) -> int8`.
fn lo_lseek64(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let offset = int8_arg(args, 1)?;
    let whence = int4_arg(args, 2)?;
    let position = seek_descriptor(fd, offset, whence)?;
    i64::try_from(position).map(Datum::Int8).map_err(|_| FuncError::Runtime {
        sqlstate: "22003",
        message: format!("lo_lseek64 result out of range for large-object descriptor {fd}"),
    })
}

/// `lo_tell(fd int4) -> int4`.
fn lo_tell(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let position = with_descriptor(fd, |descriptor| Ok(descriptor.position))?;
    i32::try_from(position).map(Datum::Int4).map_err(|_| FuncError::Runtime {
        sqlstate: "22003",
        message: format!("lo_tell result out of range for large-object descriptor {fd}"),
    })
}

/// `lo_tell64(fd int4) -> int8`.
fn lo_tell64(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let position = with_descriptor(fd, |descriptor| Ok(descriptor.position))?;
    i64::try_from(position).map(Datum::Int8).map_err(|_| FuncError::Runtime {
        sqlstate: "22003",
        message: format!("lo_tell64 result out of range for large-object descriptor {fd}"),
    })
}

/// Truncates or zero-extends the large object behind descriptor `fd`.
fn truncate_descriptor(fd: i32, length: i64) -> Result<Datum, FuncError> {
    if length < 0 {
        return Err(invalid_parameter(format!(
            "invalid large object truncation target: {length}"
        )));
    }
    let length = usize::try_from(length).map_err(|_| FuncError::Overflow)?;
    with_descriptor(fd, |descriptor| {
        let mut objects = objects();
        let object = objects
            .get_mut(&descriptor.oid)
            .ok_or_else(|| missing_object(descriptor.oid))?;
        if length <= object.len() {
            object.truncate(length);
        } else {
            object.resize(length, 0);
        }
        Ok(Datum::Int4(0))
    })
}

/// `lo_truncate(fd int4, len int4) -> int4`.
fn lo_truncate(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let length = i64::from(int4_arg(args, 1)?);
    truncate_descriptor(fd, length)
}

/// `lo_truncate64(fd int4, len int8) -> int4`.
fn lo_truncate64(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let length = int8_arg(args, 1)?;
    truncate_descriptor(fd, length)
}

/// `loread(fd int4, len int4) -> bytea`.
fn loread(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let length = int4_arg(args, 1)?;
    if length < 0 {
        return Err(invalid_parameter("requested length cannot be negative"));
    }
    with_descriptor(fd, |descriptor| {
        let objects = objects();
        let data = objects
            .get(&descriptor.oid)
            .ok_or_else(|| missing_object(descriptor.oid))?;
        if descriptor.position >= data.len() {
            return Ok(Datum::Bytea(Vec::new()));
        }
        let start = descriptor.position;
        let end = start
            .saturating_add(length as usize)
            .min(data.len());
        let bytes = data[start..end].to_vec();
        descriptor.position = end;
        Ok(Datum::Bytea(bytes))
    })
}

/// `lowrite(fd int4, data bytea) -> int4`.
fn lowrite(args: &[Datum]) -> Result<Datum, FuncError> {
    let fd = int4_arg(args, 0)?;
    let data = bytea_arg(args, 1)?;
    let written = i32::try_from(data.len()).map_err(|_| FuncError::Overflow)?;
    with_descriptor(fd, |descriptor| {
        let mut objects = objects();
        let object = objects
            .get_mut(&descriptor.oid)
            .ok_or_else(|| missing_object(descriptor.oid))?;
        let offset = descriptor.position;
        write_at(object, offset, &data)?;
        descriptor.position = offset
            .checked_add(data.len())
            .ok_or(FuncError::Overflow)?;
        Ok(Datum::Int4(written))
    })
}

/// Formats an I/O error without Rust's trailing `(os error N)` suffix.
fn io_message(error: &std::io::Error) -> String {
    let message = error.to_string();
    match message.find(" (os error ") {
        Some(index) => message[..index].to_owned(),
        None => message,
    }
}

/// Reads `path` into a new or existing large object.
fn import_file(path: &str, loid: u32) -> Result<Datum, FuncError> {
    let data = std::fs::read(path).map_err(|error| FuncError::Runtime {
        sqlstate: "58P01",
        message: format!(
            "could not open file \"{path}\" for reading: {}",
            io_message(&error)
        ),
    })?;
    store_object(loid, data).map(Datum::Oid)
}

/// `lo_import(filename text) -> oid`.
fn lo_import(args: &[Datum]) -> Result<Datum, FuncError> {
    let path = text_arg(args, 0)?;
    import_file(&path, 0)
}

/// `lo_import(filename text, loid oid) -> oid`.
fn lo_import_with_oid(args: &[Datum]) -> Result<Datum, FuncError> {
    let path = text_arg(args, 0)?;
    let loid = oid_arg(args, 1)?;
    import_file(&path, loid)
}

/// `lo_export(loid oid, filename text) -> int4`.
fn lo_export(args: &[Datum]) -> Result<Datum, FuncError> {
    let loid = oid_arg(args, 0)?;
    let path = text_arg(args, 1)?;
    let data = {
        let objects = objects();
        objects
            .get(&loid)
            .cloned()
            .ok_or_else(|| missing_object(loid))?
    };
    std::fs::write(&path, data).map_err(|error| FuncError::Runtime {
        sqlstate: "58P01",
        message: format!(
            "could not open file \"{path}\" for writing: {}",
            io_message(&error)
        ),
    })?;
    Ok(Datum::Int4(1))
}
