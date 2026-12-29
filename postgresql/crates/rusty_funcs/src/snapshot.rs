//! Transaction snapshot information functions.
//!
//! The function registry cannot access the server's MVCC state directly, so
//! the engine installs the current snapshot text on the evaluating thread via
//! [`set_current_snapshot`]. When no snapshot is installed (for example in
//! constant `SELECT` evaluation outside a transaction) the deterministic valid
//! snapshot `1:1:` is reported. `txid_status` likewise uses an optional
//! provider and otherwise reports `committed` for positive transaction ids.

use std::cell::RefCell;
use std::sync::Arc;

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_INT4, OID_INT8, OID_INT8_ARRAY, OID_TEXT, OID_XID, OID_XID8,
};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Resolves the commit status of a transaction id installed by the server.
pub type TxidStatusProvider = Arc<dyn Fn(u32) -> Option<String> + Send + Sync>;

thread_local! {
    /// Per-thread snapshot text installed by the engine for one statement.
    static CURRENT_SNAPSHOT: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Per-thread transaction-status provider installed by the engine.
    static TXID_STATUS_PROVIDER: RefCell<Option<TxidStatusProvider>> =
        const { RefCell::new(None) };
}

/// Installs the current snapshot text for the current thread and returns the
/// previous value.
pub fn set_current_snapshot(snapshot: Option<String>) -> Option<String> {
    CURRENT_SNAPSHOT.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), snapshot))
}

/// Installs a transaction-status provider for the current thread and returns
/// the previous provider.
pub fn set_txid_status_provider(
    provider: Option<TxidStatusProvider>,
) -> Option<TxidStatusProvider> {
    TXID_STATUS_PROVIDER.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), provider))
}

/// Returns the snapshot text installed for the current thread.
#[must_use]
pub fn current_snapshot_text() -> String {
    CURRENT_SNAPSHOT
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(|| "1:1:".to_owned())
}

/// Registers the snapshot functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for name in ["txid_current_snapshot", "pg_current_snapshot"] {
        registry.register_builtin(
            name,
            &[],
            OID_TEXT,
            crate::function::FunctionKind::Scalar,
            crate::function::Volatility::Stable,
            true,
            crate::function::Implementation::Scalar(current_snapshot),
        )?;
    }
    for name in ["txid_snapshot_xmin", "pg_snapshot_xmin"] {
        scalar(registry, name, &[OID_TEXT], OID_INT8, true, snapshot_xmin)?;
    }
    for name in ["txid_snapshot_xmax", "pg_snapshot_xmax"] {
        scalar(registry, name, &[OID_TEXT], OID_INT8, true, snapshot_xmax)?;
    }
    for name in ["txid_snapshot_xip", "pg_snapshot_xip"] {
        scalar(
            registry,
            name,
            &[OID_TEXT],
            OID_INT8_ARRAY,
            true,
            snapshot_xip,
        )?;
    }
    scalar(
        registry,
        "txid_visible_in_snapshot",
        &[OID_INT8, OID_TEXT],
        OID_BOOL,
        true,
        txid_visible_in_snapshot,
    )?;
    scalar(
        registry,
        "txid_status",
        &[OID_INT8],
        OID_TEXT,
        true,
        txid_status,
    )?;
    for args in [
        &[OID_XID8][..],
        &[OID_INT8],
        &[OID_INT4],
        &[OID_XID],
        &[OID_TEXT],
    ] {
        registry.register_builtin(
            "pg_xact_status",
            args,
            OID_TEXT,
            crate::function::FunctionKind::Scalar,
            crate::function::Volatility::Volatile,
            false,
            crate::function::Implementation::Scalar(pg_xact_status),
        )?;
    }
    Ok(())
}

/// A parsed `xmin:xmax:xip1,xip2,...` snapshot.
pub(crate) struct ParsedSnapshot {
    pub(crate) xmin: u32,
    pub(crate) xmax: u32,
    pub(crate) xip: Vec<u32>,
}

/// Builds the invalid-syntax error for snapshot text.
fn invalid_snapshot(text: &str) -> FuncError {
    FuncError::InvalidTextRepresentation(format!(
        "invalid input syntax for type txid_snapshot: \"{text}\""
    ))
}

/// Parses and validates snapshot text.
pub(crate) fn parse_snapshot(text: &str) -> Result<ParsedSnapshot, FuncError> {
    let trimmed = text.trim();
    let mut parts = trimmed.split(':');
    let xmin_text = parts.next().ok_or_else(|| invalid_snapshot(text))?;
    let xmax_text = parts.next().ok_or_else(|| invalid_snapshot(text))?;
    let xip_text = parts.next().ok_or_else(|| invalid_snapshot(text))?;
    if parts.next().is_some() {
        return Err(invalid_snapshot(text));
    }
    let parse_component = |component: &str| -> Result<u32, FuncError> {
        component
            .trim()
            .parse::<u32>()
            .map_err(|_| invalid_snapshot(text))
    };
    let xmin = parse_component(xmin_text)?;
    let xmax = parse_component(xmax_text)?;
    if xmax < xmin {
        return Err(FuncError::InvalidArgument(format!(
            "invalid snapshot: xmax {xmax} precedes xmin {xmin}"
        )));
    }
    let mut xip = Vec::new();
    if !xip_text.trim().is_empty() {
        let mut previous: Option<u32> = None;
        for entry in xip_text.split(',') {
            let xid = parse_component(entry)?;
            if xid < xmin || xid >= xmax {
                return Err(FuncError::InvalidArgument(format!(
                    "invalid snapshot: xip entry {xid} is outside [{xmin}, {xmax})"
                )));
            }
            if previous.is_some_and(|previous| previous >= xid) {
                return Err(FuncError::InvalidArgument(
                    "invalid snapshot: xip entries are not strictly ascending".to_owned(),
                ));
            }
            previous = Some(xid);
            xip.push(xid);
        }
    }
    Ok(ParsedSnapshot { xmin, xmax, xip })
}

/// `txid_current_snapshot()` / `pg_current_snapshot()`.
fn current_snapshot(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(current_snapshot_text()))
}

/// `txid_snapshot_xmin(txid_snapshot)` / `pg_snapshot_xmin(pg_snapshot)`.
fn snapshot_xmin(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let snapshot = parse_snapshot(text)?;
    Ok(Datum::Int8(i64::from(snapshot.xmin)))
}

/// `txid_snapshot_xmax(txid_snapshot)` / `pg_snapshot_xmax(pg_snapshot)`.
fn snapshot_xmax(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let snapshot = parse_snapshot(text)?;
    Ok(Datum::Int8(i64::from(snapshot.xmax)))
}

/// `txid_snapshot_xip(txid_snapshot)` / `pg_snapshot_xip(pg_snapshot)`.
fn snapshot_xip(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let snapshot = parse_snapshot(text)?;
    Ok(Datum::Array(
        snapshot
            .xip
            .into_iter()
            .map(|xid| Datum::Int8(i64::from(xid)))
            .collect(),
    ))
}

/// `txid_visible_in_snapshot(xid, txid_snapshot)`.
fn txid_visible_in_snapshot(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid = match args.first() {
        Some(Datum::Int8(value)) => *value,
        Some(Datum::Int4(value)) => i64::from(*value),
        Some(Datum::Int2(value)) => i64::from(*value),
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "expected bigint, got {}",
                other.map_or("missing", |value| value.type_name())
            )));
        }
    };
    let text = text_arg(args, 1)?;
    let snapshot = parse_snapshot(text)?;
    let visible = xid >= 0
        && u32::try_from(xid).is_ok_and(|xid| {
            xid >= snapshot.xmin && xid < snapshot.xmax && !snapshot.xip.contains(&xid)
        });
    Ok(Datum::Bool(visible))
}

/// `txid_status(xid)`.
///
/// Returns `NULL` for zero or out-of-range ids, the installed provider's
/// status when available, and otherwise `committed` for positive ids.
fn txid_status(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid = match args.first() {
        Some(Datum::Int8(value)) => *value,
        Some(Datum::Int4(value)) => i64::from(*value),
        Some(Datum::Int2(value)) => i64::from(*value),
        other => {
            return Err(FuncError::InvalidArgument(format!(
                "expected bigint, got {}",
                other.map_or("missing", |value| value.type_name())
            )));
        }
    };
    if xid <= 0 {
        return Ok(Datum::Null);
    }
    let Ok(xid) = u32::try_from(xid) else {
        return Ok(Datum::Null);
    };
    let status = TXID_STATUS_PROVIDER.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|provider| provider(xid))
    });
    match status {
        Some(status) => Ok(Datum::Text(status)),
        None => Ok(Datum::Text("committed".to_owned())),
    }
}

/// `pg_xact_status(xid8)`.
///
/// Returns the commit status of a transaction id known to the commit log,
/// and `NULL` for invalid, out-of-range or future ids.
fn pg_xact_status(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid: u64 = match args.first() {
        Some(Datum::Xid8(value)) => value.0,
        Some(Datum::Xid(value)) => u64::from(value.0),
        Some(Datum::Int8(value)) if *value >= 0 => *value as u64,
        Some(Datum::Int4(value)) if *value >= 0 => u64::from(*value as u32),
        Some(Datum::Int2(value)) if *value >= 0 => u64::from(*value as u16),
        Some(Datum::Text(value)) => value.trim().parse::<u64>().map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type xid8: \"{value}\""
            ))
        })?,
        Some(Datum::Int8(_)) | Some(Datum::Int4(_)) | Some(Datum::Int2(_)) => {
            return Ok(Datum::Null);
        }
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected xid8, got {}",
                other.type_name()
            )));
        }
    };
    if xid == 0 || xid > u64::from(u32::MAX) {
        return Ok(Datum::Null);
    }
    let xid = xid as u32;
    let status = TXID_STATUS_PROVIDER.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|provider| provider(xid))
    });
    Ok(status.map_or(Datum::Null, Datum::Text))
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(FuncError::InvalidArgument(format!(
            "expected text, got {}",
            other.map_or("missing", |value| value.type_name())
        ))),
    }
}
