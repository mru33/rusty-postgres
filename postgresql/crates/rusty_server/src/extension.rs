//! Built-in extension definitions and defaults.

use rusty_catalog::{BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};

use crate::ddl::ExtensionMeta;

/// Metadata of one built-in extension known to the server.
pub(crate) struct BuiltinExtension {
    /// Extension name (`pg_extension.extname`).
    pub name: &'static str,
    /// Version installed by default (`pg_extension.extversion`).
    pub default_version: &'static str,
    /// Human-readable description shown by `pg_available_extensions`.
    pub comment: &'static str,
    /// Fixed OID of the `pg_extension` row.
    pub oid: u32,
}

/// OID of the built-in `plpgsql` extension.
pub(crate) const PLPGSQL_EXTENSION_OID: u32 = 13_501;

/// Every extension this server can install.
pub(crate) const BUILTIN_EXTENSIONS: &[BuiltinExtension] = &[BuiltinExtension {
    name: "plpgsql",
    default_version: "1.0",
    comment: "PL/pgSQL procedural language",
    oid: PLPGSQL_EXTENSION_OID,
}];

/// Looks up a built-in extension by name.
pub(crate) fn builtin_extension(name: &str) -> Option<&'static BuiltinExtension> {
    BUILTIN_EXTENSIONS
        .iter()
        .find(|extension| extension.name == name)
}

/// Builds the default catalog metadata of a built-in extension.
pub(crate) fn default_extension_meta(extension: &BuiltinExtension) -> ExtensionMeta {
    ExtensionMeta {
        oid: extension.oid,
        name: extension.name.to_owned(),
        owner: BOOTSTRAP_SUPERUSER.value(),
        namespace: PG_CATALOG_NAMESPACE.value(),
        relocatable: false,
        version: extension.default_version.to_owned(),
        config: Vec::new(),
    }
}
