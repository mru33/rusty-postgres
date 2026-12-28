//! Advisory lock functions.
//!
//! The registry is a static function table without a cross-session lock
//! manager, so advisory locks are tracked in-process. Each 64-bit key stores
//! an exclusive holder count and a shared holder count. Blocking acquisition
//! records the lock without waiting, while `pg_try_*` reports whether the
//! lock could be acquired without conflicting with existing holders.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT8, OID_VOID};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::registry::Registry;

/// Holder counts for one advisory lock key.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LockCounts {
    /// Number of exclusive holders.
    exclusive: u32,
    /// Number of shared holders.
    shared: u32,
}

impl LockCounts {
    /// Returns true when no holder remains.
    fn is_empty(self) -> bool {
        self.exclusive == 0 && self.shared == 0
    }
}

/// In-process advisory lock table keyed by the combined 64-bit lock key.
static ADVISORY_LOCKS: LazyLock<Mutex<HashMap<i64, LockCounts>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Returns the lock table guard, recovering from a poisoned mutex.
fn locks() -> std::sync::MutexGuard<'static, HashMap<i64, LockCounts>> {
    ADVISORY_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Combines two 32-bit advisory lock keys into PostgreSQL's 64-bit key form.
pub(crate) fn combine_key(key1: i32, key2: i32) -> i64 {
    (i64::from(key1) << 32) | (i64::from(key2) as u32 as i64)
}

/// Acquires an exclusive advisory lock, recording it even if it would block.
pub(crate) fn lock_exclusive(key: i64) {
    let mut table = locks();
    let counts = table.entry(key).or_default();
    counts.exclusive = counts.exclusive.saturating_add(1);
}

/// Tries to acquire an exclusive advisory lock without conflict.
pub(crate) fn try_lock_exclusive(key: i64) -> bool {
    let mut table = locks();
    let counts = table.entry(key).or_default();
    if counts.exclusive == 0 && counts.shared == 0 {
        counts.exclusive = 1;
        true
    } else {
        false
    }
}

/// Acquires a shared advisory lock, recording it even if it would block.
pub(crate) fn lock_shared(key: i64) {
    let mut table = locks();
    let counts = table.entry(key).or_default();
    counts.shared = counts.shared.saturating_add(1);
}

/// Tries to acquire a shared advisory lock without an exclusive conflict.
pub(crate) fn try_lock_shared(key: i64) -> bool {
    let mut table = locks();
    let counts = table.entry(key).or_default();
    if counts.exclusive == 0 {
        counts.shared = counts.shared.saturating_add(1);
        true
    } else {
        false
    }
}

/// Releases one exclusive advisory lock, returning whether one was held.
pub(crate) fn unlock_exclusive(key: i64) -> bool {
    let mut table = locks();
    let Some(counts) = table.get_mut(&key) else {
        return false;
    };
    if counts.exclusive == 0 {
        return false;
    }
    counts.exclusive -= 1;
    let empty = counts.is_empty();
    if empty {
        table.remove(&key);
    }
    true
}

/// Releases one shared advisory lock, returning whether one was held.
pub(crate) fn unlock_shared(key: i64) -> bool {
    let mut table = locks();
    let Some(counts) = table.get_mut(&key) else {
        return false;
    };
    if counts.shared == 0 {
        return false;
    }
    counts.shared -= 1;
    let empty = counts.is_empty();
    if empty {
        table.remove(&key);
    }
    true
}

/// Releases every advisory lock held in this process.
pub(crate) fn unlock_all() {
    locks().clear();
}

/// Registers the advisory lock functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let signatures: [&[u32]; 2] = [&[OID_INT8], &[OID_INT4, OID_INT4]];
    for (name, function) in [
        ("pg_advisory_lock", pg_advisory_lock as ScalarFn),
        ("pg_advisory_lock_shared", pg_advisory_lock_shared),
        ("pg_advisory_xact_lock", pg_advisory_xact_lock),
        ("pg_advisory_xact_lock_shared", pg_advisory_xact_lock_shared),
    ] {
        for args in signatures {
            registry.register_builtin(
                name,
                args,
                OID_VOID,
                FunctionKind::Scalar,
                Volatility::Volatile,
                true,
                Implementation::Scalar(function),
            )?;
        }
    }
    for (name, function) in [
        ("pg_try_advisory_lock", pg_try_advisory_lock as ScalarFn),
        ("pg_try_advisory_lock_shared", pg_try_advisory_lock_shared),
        ("pg_try_advisory_xact_lock", pg_try_advisory_xact_lock),
        (
            "pg_try_advisory_xact_lock_shared",
            pg_try_advisory_xact_lock_shared,
        ),
    ] {
        for args in signatures {
            registry.register_builtin(
                name,
                args,
                OID_BOOL,
                FunctionKind::Scalar,
                Volatility::Volatile,
                true,
                Implementation::Scalar(function),
            )?;
        }
    }
    for (name, function) in [
        ("pg_advisory_unlock", pg_advisory_unlock as ScalarFn),
        ("pg_advisory_unlock_shared", pg_advisory_unlock_shared),
    ] {
        for args in signatures {
            registry.register_builtin(
                name,
                args,
                OID_BOOL,
                FunctionKind::Scalar,
                Volatility::Volatile,
                true,
                Implementation::Scalar(function),
            )?;
        }
    }
    registry.register_builtin(
        "pg_advisory_unlock_all",
        &[],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_advisory_unlock_all),
    )?;
    Ok(())
}

/// Extracts a single `int8` advisory key.
fn single_key(args: &[Datum]) -> Result<i64, FuncError> {
    match args.first() {
        Some(Datum::Int8(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(i64::from(*value)),
        Some(Datum::Int2(value)) => Ok(i64::from(*value)),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Extracts an `int4` advisory key component.
fn int4_key(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        Some(Datum::Int2(value)) => Ok(i32::from(*value)),
        Some(Datum::Int8(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts either the single-key or two-key advisory lock key.
fn advisory_key(args: &[Datum]) -> Result<i64, FuncError> {
    if args.len() == 2 {
        Ok(combine_key(int4_key(args, 0)?, int4_key(args, 1)?))
    } else {
        single_key(args)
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

/// `pg_advisory_lock(key)`: acquires an exclusive advisory lock.
fn pg_advisory_lock(args: &[Datum]) -> Result<Datum, FuncError> {
    lock_exclusive(advisory_key(args)?);
    Ok(Datum::Null)
}

/// `pg_advisory_lock_shared(key)`: acquires a shared advisory lock.
fn pg_advisory_lock_shared(args: &[Datum]) -> Result<Datum, FuncError> {
    lock_shared(advisory_key(args)?);
    Ok(Datum::Null)
}

/// `pg_advisory_xact_lock(key)`: acquires a transaction advisory lock.
fn pg_advisory_xact_lock(args: &[Datum]) -> Result<Datum, FuncError> {
    lock_exclusive(advisory_key(args)?);
    Ok(Datum::Null)
}

/// `pg_advisory_xact_lock_shared(key)`: acquires a shared transaction lock.
fn pg_advisory_xact_lock_shared(args: &[Datum]) -> Result<Datum, FuncError> {
    lock_shared(advisory_key(args)?);
    Ok(Datum::Null)
}

/// `pg_try_advisory_lock(key)`: tries to acquire an exclusive lock.
fn pg_try_advisory_lock(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(try_lock_exclusive(advisory_key(args)?)))
}

/// `pg_try_advisory_lock_shared(key)`: tries to acquire a shared lock.
fn pg_try_advisory_lock_shared(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(try_lock_shared(advisory_key(args)?)))
}

/// `pg_try_advisory_xact_lock(key)`: tries to acquire a transaction lock.
fn pg_try_advisory_xact_lock(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(try_lock_exclusive(advisory_key(args)?)))
}

/// `pg_try_advisory_xact_lock_shared(key)`: tries a shared transaction lock.
fn pg_try_advisory_xact_lock_shared(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(try_lock_shared(advisory_key(args)?)))
}

/// `pg_advisory_unlock(key)`: releases an exclusive advisory lock.
fn pg_advisory_unlock(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(unlock_exclusive(advisory_key(args)?)))
}

/// `pg_advisory_unlock_shared(key)`: releases a shared advisory lock.
fn pg_advisory_unlock_shared(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(unlock_shared(advisory_key(args)?)))
}

/// `pg_advisory_unlock_all()`: releases every advisory lock.
fn pg_advisory_unlock_all(_: &[Datum]) -> Result<Datum, FuncError> {
    unlock_all();
    Ok(Datum::Null)
}
