//! Catalog-backed introspection data for `pg_get_*` functions.
//!
//! The function registry has no catalog access. The server installs a snapshot
//! provider of definition strings so introspection functions can return real
//! values.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Plain-data snapshot used by catalog introspection functions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogIntrospectData {
    /// View/materialized-view definition SQL keyed by relation OID.
    pub viewdefs: BTreeMap<u32, String>,
    /// Index definition SQL keyed by index OID.
    pub indexdefs: BTreeMap<u32, String>,
    /// Constraint definition SQL keyed by constraint OID.
    pub constraintdefs: BTreeMap<u32, String>,
    /// Default expressions keyed by `(relation OID, column attnum)`.
    pub column_defaults: BTreeMap<(u32, i16), String>,
}

type CatalogIntrospectProvider = fn() -> Option<Arc<CatalogIntrospectData>>;

static CATALOG_INTROSPECT_PROVIDER: Mutex<Option<CatalogIntrospectProvider>> = Mutex::new(None);

/// Installs a catalog introspection provider used by `pg_get_*` helpers.
///
/// Passing `None` clears the provider.
pub fn set_catalog_introspect_provider(provider: Option<CatalogIntrospectProvider>) {
    let mut slot = CATALOG_INTROSPECT_PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = provider;
}

/// Installs a fixed catalog introspection snapshot.
///
/// Passing `None` clears the snapshot. This is a convenience wrapper around
/// [`set_catalog_introspect_provider`].
pub fn set_catalog_introspect(data: Option<Arc<CatalogIntrospectData>>) {
    static SNAPSHOT: Mutex<Option<Arc<CatalogIntrospectData>>> = Mutex::new(None);
    fn provider() -> Option<Arc<CatalogIntrospectData>> {
        SNAPSHOT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    let mut slot = SNAPSHOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = data;
    drop(slot);
    if CATALOG_INTROSPECT_PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_none()
    {
        set_catalog_introspect_provider(Some(provider));
    }
}

/// Returns the installed catalog introspection snapshot, if any.
#[must_use]
pub fn catalog_introspect() -> Option<Arc<CatalogIntrospectData>> {
    let provider = *CATALOG_INTROSPECT_PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    provider.and_then(|f| f())
}
