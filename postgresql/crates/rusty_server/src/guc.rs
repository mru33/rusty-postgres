//! A small, typed run-time parameter (GUC) system.
//!
//! The server keeps one [`GucMap`] per session. It starts as a clone of the
//! server-wide configuration and is then modified by startup parameters and
//! `SET` statements. Values are validated against their declared
//! [`GucKind`], so a boolean parameter never holds `"banana"`.
//!
//! Only parameters known to [`GUC_DEFINITIONS`] can be used. Unknown names are
//! rejected with SQLSTATE `42704`, matching PostgreSQL's behaviour for
//! unrecognised parameters. Placeholder/custom parameters (`myapp.setting`) and
//! `pg_settings`-style introspection is not implemented yet.

use std::collections::BTreeMap;
use std::fmt;

use crate::error::DbError;

#[cfg(unix)]
const DEFAULT_SOCKET_DIR: &str = "/tmp";
#[cfg(not(unix))]
const DEFAULT_SOCKET_DIR: &str = "";

/// The type and validation rules of a parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GucKind {
    /// `on`/`off`, accepting PostgreSQL's boolean spellings.
    Bool,
    /// A signed 64-bit integer.
    Integer,
    /// A floating-point number.
    Real,
    /// One of a fixed set of strings, compared case-insensitively.
    Enum(&'static [&'static str]),
    /// Any string.
    String,
}

/// When and by whom a parameter may be changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GucContext {
    /// Fixed for the lifetime of the server (`server_version`, ...).
    Internal,
    /// Settable only on the command line at startup (`port`, ...).
    Postmaster,
    /// Settable by a superuser in an already-running server.
    Sighup,
    /// Settable at run time from any session (`log_statement`, ...).
    Backend,
    /// Settable at run time, conceptually by a superuser.
    Superuser,
    /// Settable at run time by any user (`application_name`, ...).
    User,
}

/// Where a value came from, used for precedence and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GucSource {
    /// The compiled-in default.
    Default,
    /// A configuration file (not used yet).
    ConfigurationFile,
    /// The server command line (`-c name=value`).
    CommandLine,
    /// A parameter in the client's startup packet.
    Startup,
    /// A `SET` statement in this session.
    Session,
}

/// A static description of one parameter.
#[derive(Debug)]
pub struct GucDef {
    /// Canonical (lower-case, underscore-separated) name.
    pub name: &'static str,
    /// Compiled-in default value.
    pub default_value: &'static str,
    /// Type and validation rules.
    pub kind: GucKind,
    /// Who may change it, and when.
    pub context: GucContext,
    /// One-line description shown by `SHOW ALL`.
    pub description: &'static str,
}

/// Every parameter this server understands.
pub static GUC_DEFINITIONS: &[GucDef] = &[
    GucDef {
        name: "application_name",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Name of the application connected to this session.",
    },
    GucDef {
        name: "client_encoding",
        default_value: "UTF8",
        kind: GucKind::Enum(&["UTF8"]),
        context: GucContext::User,
        description: "Character set encoding used for the client connection.",
    },
    GucDef {
        name: "data_directory",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Directory holding the database files (accepted but unused).",
    },
    GucDef {
        name: "datestyle",
        default_value: "ISO, MDY",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Display format for dates and times.",
    },
    GucDef {
        name: "default_table_access_method",
        default_value: "rustycolumnar",
        kind: GucKind::Enum(&["heap", "rustycolumnar"]),
        context: GucContext::User,
        description: "Table access method used by CREATE TABLE.",
    },
    GucDef {
        name: "default_transaction_isolation",
        default_value: "read committed",
        kind: GucKind::Enum(&[
            "read uncommitted",
            "read committed",
            "repeatable read",
            "serializable",
        ]),
        context: GucContext::User,
        description: "Isolation level of each new transaction.",
    },
    GucDef {
        name: "hba_file",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Host-based authentication rules (defaults to PGDATA/pg_hba.conf).",
    },
    GucDef {
        name: "integer_datetimes",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::Internal,
        description: "Whether date/time values are stored as integers.",
    },
    GucDef {
        name: "intervalstyle",
        default_value: "postgres",
        kind: GucKind::Enum(&["postgres", "postgres_verbose", "sql_standard", "iso_8601"]),
        context: GucContext::User,
        description: "Display format for interval values.",
    },
    GucDef {
        name: "is_superuser",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::Internal,
        description: "Whether the current role has superuser privileges.",
    },
    GucDef {
        name: "listen_addresses",
        default_value: "127.0.0.1",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Comma-separated addresses the server listens on.",
    },
    GucDef {
        name: "log_connections",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::Backend,
        description: "Log each incoming connection.",
    },
    GucDef {
        name: "log_statement",
        default_value: "all",
        kind: GucKind::Enum(&["none", "all"]),
        context: GucContext::Backend,
        description: "Log every statement (all) or none.",
    },
    GucDef {
        name: "max_connections",
        default_value: "100",
        kind: GucKind::Integer,
        context: GucContext::Postmaster,
        description: "Maximum number of concurrent client connections.",
    },
    GucDef {
        name: "port",
        default_value: "5432",
        kind: GucKind::Integer,
        context: GucContext::Postmaster,
        description: "TCP port the server listens on.",
    },
    GucDef {
        name: "search_path",
        default_value: "\"$user\", public",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Schema search order for unqualified names.",
    },
    GucDef {
        name: "server_encoding",
        default_value: "UTF8",
        kind: GucKind::Enum(&["UTF8"]),
        context: GucContext::Internal,
        description: "Character set encoding of the database.",
    },
    GucDef {
        name: "server_version",
        default_value: crate::version::PG_VERSION,
        kind: GucKind::String,
        context: GucContext::Internal,
        description: "PostgreSQL-compatible server version.",
    },
    GucDef {
        name: "server_version_num",
        default_value: crate::version::PG_VERSION_NUM_TEXT,
        kind: GucKind::Integer,
        context: GucContext::Internal,
        description: "Server version as an integer.",
    },
    GucDef {
        name: "session_authorization",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Role name used for this session.",
    },
    GucDef {
        name: "ssl",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Postmaster,
        description: "Whether the server accepts TLS connections.",
    },
    GucDef {
        name: "ssl_cert_file",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Path to the server certificate.",
    },
    GucDef {
        name: "ssl_key_file",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Path to the server private key.",
    },
    GucDef {
        name: "standard_conforming_strings",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether ordinary strings treat backslashes literally.",
    },
    GucDef {
        name: "timezone",
        default_value: "UTC",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Time zone used for displaying timestamps.",
    },
    GucDef {
        name: "transaction_isolation",
        default_value: "read committed",
        kind: GucKind::Enum(&[
            "read uncommitted",
            "read committed",
            "repeatable read",
            "serializable",
        ]),
        context: GucContext::User,
        description: "Isolation level of the current transaction.",
    },
    GucDef {
        name: "client_min_messages",
        default_value: "notice",
        kind: GucKind::Enum(&[
            "debug5", "debug4", "debug3", "debug2", "debug1", "log", "notice", "warning",
            "error",
        ]),
        context: GucContext::User,
        description: "Minimum message level sent to the client.",
    },
    GucDef {
        name: "enable_bitmapscan",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_hashagg",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_hashjoin",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_indexscan",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_material",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_mergejoin",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_nestloop",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_seqscan",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_sort",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "extra_float_digits",
        default_value: "1",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Accepted floating-point display setting.",
    },
    GucDef {
        name: "statement_timeout",
        default_value: "0",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Accepted statement timeout in milliseconds.",
    },
    GucDef {
        name: "synchronous_commit",
        default_value: "on",
        kind: GucKind::Enum(&["on", "off", "local", "remote_write", "remote_apply"]),
        context: GucContext::User,
        description: "Accepted durability setting.",
    },
    GucDef {
        name: "unix_socket_directories",
        default_value: DEFAULT_SOCKET_DIR,
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Directories in which Unix-domain sockets are created.",
    },
    GucDef {
        name: "vectorized_batch_size",
        default_value: "1024",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Rows per batch produced by the vectorized executor.",
    },
];

/// Looks up a parameter definition by canonical name.
#[must_use]
pub fn definition(name: &str) -> Option<&'static GucDef> {
    GUC_DEFINITIONS.iter().find(|def| def.name == name)
}

/// An error produced while reading or changing a parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GucError {
    /// The parameter name is not known.
    Unknown {
        /// The name as the user wrote it.
        name: String,
    },
    /// The parameter exists but may not be changed in this context.
    ReadOnly {
        /// Canonical parameter name.
        name: String,
    },
    /// The value does not type-check.
    InvalidValue {
        /// Canonical parameter name.
        name: String,
        /// The rejected value.
        value: String,
        /// Optional explanation of the accepted values.
        hint: Option<String>,
    },
}

impl GucError {
    /// Converts the error into a protocol-ready [`DbError`].
    #[must_use]
    pub fn to_db_error(&self) -> DbError {
        match self {
            Self::Unknown { name } => DbError::unrecognized_parameter(name),
            Self::ReadOnly { name } => DbError::new(
                crate::error::sqlstate::CANT_CHANGE_RUNTIME_PARAM,
                format!("parameter \"{name}\" cannot be changed now"),
            ),
            Self::InvalidValue { name, value, hint } => {
                let error = DbError::invalid_parameter_value(name, value);
                match hint {
                    Some(hint) => error.with_hint(hint.clone()),
                    None => error,
                }
            }
        }
    }
}

impl fmt::Display for GucError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { name } => {
                write!(f, "unrecognized configuration parameter \"{name}\"")
            }
            Self::ReadOnly { name } => write!(f, "parameter \"{name}\" cannot be changed now"),
            Self::InvalidValue { name, value, .. } => {
                write!(f, "invalid value for parameter \"{name}\": \"{value}\"")
            }
        }
    }
}

impl std::error::Error for GucError {}

impl From<GucError> for DbError {
    fn from(error: GucError) -> Self {
        error.to_db_error()
    }
}

/// One parameter's current value and provenance.
#[derive(Clone, Debug)]
struct GucEntry {
    value: String,
    source: GucSource,
}

/// A session's set of parameter values.
#[derive(Clone, Debug)]
pub struct GucMap {
    entries: BTreeMap<&'static str, GucEntry>,
}

impl GucMap {
    /// Creates a map containing every known parameter at its default.
    #[must_use]
    pub fn with_defaults() -> Self {
        let entries = GUC_DEFINITIONS
            .iter()
            .map(|def| {
                (
                    def.name,
                    GucEntry {
                        value: def.default_value.to_owned(),
                        source: GucSource::Default,
                    },
                )
            })
            .collect();
        Self { entries }
    }

    /// Resolves a user-written name to its canonical form.
    ///
    /// Matching is case-insensitive. PostgreSQL's multi-word spellings such as
    /// `time zone` and `date style` are mapped to their canonical names, and
    /// spaces are otherwise treated as underscores.
    #[must_use]
    pub fn canonical_name(raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_lowercase();
        let collapsed = lower.split_whitespace().collect::<Vec<_>>().join(" ");
        let normalized = match collapsed.as_str() {
            "time zone" => "timezone",
            "date style" => "datestyle",
            "client encoding" => "client_encoding",
            "server encoding" => "server_encoding",
            "standard conforming strings" => "standard_conforming_strings",
            "search path" => "search_path",
            "application name" => "application_name",
            "integer datetimes" => "integer_datetimes",
            "interval style" => "intervalstyle",
            "transaction isolation" => "transaction_isolation",
            "default transaction isolation" => "default_transaction_isolation",
            "session authorization" => "session_authorization",
            "unix socket directories" => "unix_socket_directories",
            "data directory" => "data_directory",
            "listen addresses" => "listen_addresses",
            other => other,
        };
        let key = normalized.replace(' ', "_");
        definition(&key).map(|def| def.name)
    }

    /// Returns the current value of a parameter, if it is known.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        let canonical = Self::canonical_name(name)?;
        self.entries
            .get(canonical)
            .map(|entry| entry.value.as_str())
    }

    /// Returns the source of a parameter's current value.
    #[must_use]
    pub fn source(&self, name: &str) -> Option<GucSource> {
        let canonical = Self::canonical_name(name)?;
        self.entries.get(canonical).map(|entry| entry.source)
    }

    /// Sets a parameter, validating its value.
    ///
    /// # Errors
    ///
    /// Returns [`GucError::Unknown`] for an unknown name,
    /// [`GucError::ReadOnly`] when the parameter cannot be changed from
    /// `source`, and [`GucError::InvalidValue`] when the value does not match
    /// the parameter's type.
    pub fn set(&mut self, name: &str, value: &str, source: GucSource) -> Result<(), GucError> {
        let def = definition_of(name)?;
        if !can_set(def, source) {
            return Err(GucError::ReadOnly {
                name: def.name.to_owned(),
            });
        }
        let value = validate(def, value)?;
        if let Some(entry) = self.entries.get_mut(def.name) {
            entry.value = value;
            entry.source = source;
        }
        Ok(())
    }

    /// Restores a parameter's compiled-in default.
    ///
    /// # Errors
    ///
    /// Same as [`set`](Self::set), except that the default always validates.
    pub fn reset(&mut self, name: &str, source: GucSource) -> Result<(), GucError> {
        let def = definition_of(name)?;
        if !can_set(def, source) {
            return Err(GucError::ReadOnly {
                name: def.name.to_owned(),
            });
        }
        if let Some(entry) = self.entries.get_mut(def.name) {
            entry.value = def.default_value.to_owned();
            entry.source = GucSource::Default;
        }
        Ok(())
    }

    /// Iterates over all parameters in canonical name order.
    pub fn settings(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.entries
            .iter()
            .map(|(name, entry)| (*name, entry.value.as_str()))
    }
}

impl Default for GucMap {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// Resolves `name` to its definition, producing the canonical error.
fn definition_of(name: &str) -> Result<&'static GucDef, GucError> {
    GucMap::canonical_name(name)
        .and_then(definition)
        .ok_or_else(|| GucError::Unknown {
            name: name.to_owned(),
        })
}

/// Whether `source` may change `def`.
fn can_set(def: &GucDef, source: GucSource) -> bool {
    match def.context {
        GucContext::Internal => false,
        GucContext::Postmaster => source == GucSource::CommandLine,
        GucContext::Sighup | GucContext::Backend | GucContext::Superuser | GucContext::User => true,
    }
}

/// Validates `value` and returns its normalized form.
fn validate(def: &GucDef, value: &str) -> Result<String, GucError> {
    let invalid = |hint: Option<String>| GucError::InvalidValue {
        name: def.name.to_owned(),
        value: value.to_owned(),
        hint,
    };

    match def.kind {
        GucKind::Bool => match value.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" | "t" | "y" => Ok("on".to_owned()),
            "off" | "false" | "no" | "0" | "f" | "n" => Ok("off".to_owned()),
            _ => Err(invalid(Some(
                "Valid values are \"on\" and \"off\".".to_owned(),
            ))),
        },
        GucKind::Integer => {
            let parsed = value
                .trim()
                .parse::<i64>()
                .map_err(|_| invalid(Some("Value must be an integer.".to_owned())))?;
            if def.name == "port" && !(0..=65_535).contains(&parsed) {
                return Err(invalid(Some(
                    "Port must be between 0 and 65535.".to_owned(),
                )));
            }
            if def.name == "max_connections" && parsed < 1 {
                return Err(invalid(Some(
                    "max_connections must be at least 1.".to_owned(),
                )));
            }
            Ok(parsed.to_string())
        }
        GucKind::Real => value
            .trim()
            .parse::<f64>()
            .map(|parsed| parsed.to_string())
            .map_err(|_| invalid(Some("Value must be a number.".to_owned()))),
        GucKind::Enum(options) => {
            let wanted = normalize_word(value);
            for option in options {
                if normalize_word(option) == wanted {
                    return Ok((*option).to_owned());
                }
            }
            if matches!(def.name, "client_encoding" | "server_encoding") {
                match wanted.as_str() {
                    "utf8" | "unicode" => return Ok("UTF8".to_owned()),
                    _ => {}
                }
            }
            Err(invalid(Some(format!(
                "Valid values are: {}.",
                options
                    .iter()
                    .map(|option| format!("\"{option}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))))
        }
        GucKind::String => Ok(value.to_owned()),
    }
}

/// Lower-cases and folds separators so `UTF-8`, `utf_8` and `UTF8` compare
/// equal.
fn normalize_word(value: &str) -> String {
    value
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|character| !matches!(character, '-' | '_' | ' '))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_present_and_typed() {
        let gucs = GucMap::with_defaults();
        assert_eq!(gucs.get("server_version"), Some(crate::version::PG_VERSION));
        assert_eq!(gucs.get("port"), Some("5432"));
        assert_eq!(gucs.get("standard_conforming_strings"), Some("on"));
        assert_eq!(gucs.get("client_encoding"), Some("UTF8"));
        assert_eq!(gucs.source("port"), Some(GucSource::Default));
    }

    #[test]
    fn canonical_names_accept_aliases() {
        assert_eq!(GucMap::canonical_name("TIME ZONE"), Some("timezone"));
        assert_eq!(GucMap::canonical_name("DateStyle"), Some("datestyle"));
        assert_eq!(
            GucMap::canonical_name("standard conforming strings"),
            Some("standard_conforming_strings")
        );
        assert_eq!(GucMap::canonical_name("search_path"), Some("search_path"));
        assert_eq!(GucMap::canonical_name("no_such_guc"), None);
    }

    #[test]
    fn boolean_values_are_normalized() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("log_connections", "FALSE", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("log_connections"), Some("off"));
        gucs.set("log_connections", "yes", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("log_connections"), Some("on"));
        assert!(matches!(
            gucs.set("log_connections", "banana", GucSource::Session),
            Err(GucError::InvalidValue { .. })
        ));
    }

    #[test]
    fn integer_and_enum_values_are_validated() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("port", "6543", GucSource::CommandLine).unwrap();
        assert_eq!(gucs.get("port"), Some("6543"));
        assert!(matches!(
            gucs.set("port", "70000", GucSource::CommandLine),
            Err(GucError::InvalidValue { .. })
        ));
        assert!(matches!(
            gucs.set("port", "abc", GucSource::CommandLine),
            Err(GucError::InvalidValue { .. })
        ));

        gucs.set("log_statement", "NONE", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("log_statement"), Some("none"));
        assert!(matches!(
            gucs.set("log_statement", "sometimes", GucSource::Session),
            Err(GucError::InvalidValue { .. })
        ));
    }

    #[test]
    fn encodings_accept_common_spellings() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("client_encoding", "utf-8", GucSource::Startup)
            .unwrap();
        assert_eq!(gucs.get("client_encoding"), Some("UTF8"));
        gucs.set("client_encoding", "unicode", GucSource::Startup)
            .unwrap();
        assert_eq!(gucs.get("client_encoding"), Some("UTF8"));
    }

    #[test]
    fn unknown_parameter_is_rejected() {
        let mut gucs = GucMap::with_defaults();
        match gucs.set("not_a_guc", "1", GucSource::Session) {
            Err(GucError::Unknown { name }) => assert_eq!(name, "not_a_guc"),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn read_only_parameters_cannot_be_changed_by_clients() {
        let mut gucs = GucMap::with_defaults();
        assert!(matches!(
            gucs.set("server_version", "9.9", GucSource::Session),
            Err(GucError::ReadOnly { .. })
        ));
        assert!(matches!(
            gucs.set("port", "1234", GucSource::Session),
            Err(GucError::ReadOnly { .. })
        ));
        // The command line is allowed to configure postmaster parameters.
        gucs.set("port", "1234", GucSource::CommandLine).unwrap();
    }

    #[test]
    fn reset_restores_defaults() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("application_name", "psql", GucSource::Startup)
            .unwrap();
        assert_eq!(gucs.get("application_name"), Some("psql"));
        gucs.reset("application_name", GucSource::Session).unwrap();
        assert_eq!(gucs.get("application_name"), Some(""));
        assert_eq!(gucs.source("application_name"), Some(GucSource::Default));
    }

    #[test]
    fn settings_iterate_in_name_order() {
        let gucs = GucMap::with_defaults();
        let names: Vec<_> = gucs.settings().map(|(name, _)| name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
        assert!(names.contains(&"server_version"));
    }

    #[test]
    fn guc_errors_map_to_sqlstates() {
        let unknown = GucError::Unknown {
            name: "x".to_owned(),
        };
        assert_eq!(unknown.to_db_error().code, "42704");
        let read_only = GucError::ReadOnly {
            name: "x".to_owned(),
        };
        assert_eq!(read_only.to_db_error().code, "55P02");
        let invalid = GucError::InvalidValue {
            name: "x".to_owned(),
            value: "y".to_owned(),
            hint: None,
        };
        assert_eq!(invalid.to_db_error().code, "22023");
    }
}
