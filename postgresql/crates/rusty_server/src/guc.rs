//! A small, typed run-time parameter (GUC) system.
//!
//! The server keeps one [`GucMap`] per session. It starts as a clone of the
//! server-wide configuration and is then modified by startup parameters and
//! `SET` statements. Values are validated against their declared
//! [`GucKind`], so a boolean parameter never holds `"banana"`.
//!
//! Parameters in [`GUC_DEFINITIONS`] are typed and validated. Two-part
//! user-defined names such as `plpgsql.extra_warnings` are also accepted and
//! stored per session. Any other unknown name is rejected with SQLSTATE
//! `42704`, matching PostgreSQL's behaviour for unrecognised parameters.
//!
//! `SET LOCAL` values live in a savepoint-like scope: [`GucMap::set_local`]
//! remembers the previous value and [`GucMap::end_local_scope`] restores it at
//! the end of the transaction, matching PostgreSQL. Integer parameters accept
//! PostgreSQL's memory and time units (`64MB`, `1s`, `500ms`).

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
        name: "autovacuum",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::Sighup,
        description: "Starts the autovacuum subprocess.",
    },
    GucDef {
        name: "autovacuum_analyze_scale_factor",
        default_value: "0.1",
        kind: GucKind::Real,
        context: GucContext::Sighup,
        description: "Fraction of table size added to the analyze threshold.",
    },
    GucDef {
        name: "autovacuum_analyze_threshold",
        default_value: "50",
        kind: GucKind::Integer,
        context: GucContext::Sighup,
        description: "Minimum number of changes before ANALYZE is triggered.",
    },
    GucDef {
        name: "autovacuum_naptime",
        default_value: "60s",
        kind: GucKind::String,
        context: GucContext::Sighup,
        description: "Time between autovacuum runs.",
    },
    GucDef {
        name: "autovacuum_vacuum_scale_factor",
        default_value: "0.2",
        kind: GucKind::Real,
        context: GucContext::Sighup,
        description: "Fraction of table size added to the vacuum threshold.",
    },
    GucDef {
        name: "autovacuum_vacuum_threshold",
        default_value: "50",
        kind: GucKind::Integer,
        context: GucContext::Sighup,
        description: "Minimum number of dead tuples before VACUUM is triggered.",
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
        name: "log_disconnections",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Backend,
        description: "Log each session termination.",
    },
    GucDef {
        name: "log_destination",
        default_value: "stderr",
        kind: GucKind::String,
        context: GucContext::Superuser,
        description: "Where to write server log output.",
    },
    GucDef {
        name: "logging_collector",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Postmaster,
        description: "Capture log output into files.",
    },
    GucDef {
        name: "log_line_prefix",
        default_value: "%m [%p] ",
        kind: GucKind::String,
        context: GucContext::Superuser,
        description: "Prefix added to each log line.",
    },
    GucDef {
        name: "log_min_error_statement",
        default_value: "error",
        kind: GucKind::Enum(&[
            "debug5", "debug4", "debug3", "debug2", "debug1", "info", "notice", "warning",
            "error", "log", "fatal", "panic",
        ]),
        context: GucContext::Superuser,
        description: "Minimum severity of errors that cause statements to be logged.",
    },
    GucDef {
        name: "shared_buffers",
        default_value: "16384",
        kind: GucKind::Integer,
        context: GucContext::Postmaster,
        description: "Number of shared memory buffers used by the server.",
    },
    GucDef {
        name: "log_statement",
        default_value: "all",
        kind: GucKind::Enum(&["none", "ddl", "mod", "all"]),
        context: GucContext::Backend,
        description: "Which statements are logged.",
    },
    GucDef {
        name: "log_min_duration_statement",
        default_value: "-1",
        kind: GucKind::Integer,
        context: GucContext::Superuser,
        description: "Log statements that run at least this many milliseconds (-1 disables).",
    },
    GucDef {
        name: "log_error_verbosity",
        default_value: "default",
        kind: GucKind::Enum(&["terse", "default", "verbose"]),
        context: GucContext::Superuser,
        description: "How much detail logged error messages carry.",
    },
    GucDef {
        name: "log_min_messages",
        default_value: "warning",
        kind: GucKind::Enum(&[
            "debug5", "debug4", "debug3", "debug2", "debug1", "info", "notice", "warning", "error",
            "log", "fatal", "panic",
        ]),
        context: GucContext::Superuser,
        description: "Minimum severity of messages written to the server log.",
    },
    GucDef {
        name: "log_duration",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Superuser,
        description: "Log the duration of every completed statement.",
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
        name: "scram_iterations",
        default_value: "4096",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Iteration count advertised for SCRAM-SHA-256.",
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
        default_value: "server.crt",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Path to the server certificate (relative names resolve in the data directory).",
    },
    GucDef {
        name: "ssl_key_file",
        default_value: "server.key",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Path to the server private key (relative names resolve in the data directory).",
    },
    GucDef {
        name: "ssl_ca_file",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::Postmaster,
        description: "Path to the CA bundle used to verify client certificates.",
    },
    GucDef {
        name: "ssl_min_protocol_version",
        default_value: "TLSv1.2",
        kind: GucKind::Enum(&["TLSv1", "TLSv1.1", "TLSv1.2", "TLSv1.3"]),
        context: GucContext::Postmaster,
        description: "Minimum accepted TLS protocol version.",
    },
    GucDef {
        name: "ssl_max_protocol_version",
        default_value: "",
        kind: GucKind::Enum(&["", "TLSv1", "TLSv1.1", "TLSv1.2", "TLSv1.3"]),
        context: GucContext::Postmaster,
        description: "Maximum accepted TLS protocol version (empty means the highest supported).",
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
            "debug5", "debug4", "debug3", "debug2", "debug1", "log", "notice", "warning", "error",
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
    GucDef {
        name: "role",
        default_value: "none",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Current role name, or none when not set.",
    },
    GucDef {
        name: "work_mem",
        default_value: "4096",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Memory available to each sort or hash operation, in kB.",
    },
    GucDef {
        name: "maintenance_work_mem",
        default_value: "65536",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Memory available to maintenance operations, in kB.",
    },
    GucDef {
        name: "effective_cache_size",
        default_value: "524288",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Planner estimate of the disk cache, in 8 kB pages.",
    },
    GucDef {
        name: "hash_mem_multiplier",
        default_value: "2",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Multiple of work_mem usable by hash-based operations.",
    },
    GucDef {
        name: "max_parallel_workers_per_gather",
        default_value: "2",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Workers a single Gather node may launch.",
    },
    GucDef {
        name: "max_parallel_workers",
        default_value: "8",
        kind: GucKind::Integer,
        context: GucContext::Superuser,
        description: "Maximum number of parallel workers.",
    },
    GucDef {
        name: "max_parallel_maintenance_workers",
        default_value: "2",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Workers a maintenance command may launch.",
    },
    GucDef {
        name: "parallel_setup_cost",
        default_value: "1000",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of launching a parallel worker.",
    },
    GucDef {
        name: "parallel_tuple_cost",
        default_value: "0.1",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of transferring a tuple between workers.",
    },
    GucDef {
        name: "min_parallel_table_scan_size",
        default_value: "8192",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Minimum table size for parallel scan, in 8 kB pages.",
    },
    GucDef {
        name: "min_parallel_index_scan_size",
        default_value: "64",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Minimum index size for parallel scan, in 8 kB pages.",
    },
    GucDef {
        name: "random_page_cost",
        default_value: "4",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of a nonsequential page fetch.",
    },
    GucDef {
        name: "seq_page_cost",
        default_value: "1",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of a sequential page fetch.",
    },
    GucDef {
        name: "cpu_tuple_cost",
        default_value: "0.01",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of processing one tuple.",
    },
    GucDef {
        name: "cpu_index_tuple_cost",
        default_value: "0.005",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of processing one index tuple.",
    },
    GucDef {
        name: "cpu_operator_cost",
        default_value: "0.0025",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Planner cost of evaluating one operator.",
    },
    GucDef {
        name: "effective_io_concurrency",
        default_value: "1",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Number of concurrent disk I/O operations.",
    },
    GucDef {
        name: "plan_cache_mode",
        default_value: "auto",
        kind: GucKind::Enum(&["auto", "force_generic_plan", "force_custom_plan"]),
        context: GucContext::User,
        description: "How cached plans are chosen for prepared statements.",
    },
    GucDef {
        name: "default_tablespace",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Tablespace used when CREATE TABLE does not name one.",
    },
    GucDef {
        name: "temp_tablespaces",
        default_value: "",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Tablespaces used for temporary tables and sort files.",
    },
    GucDef {
        name: "debug_parallel_query",
        default_value: "off",
        kind: GucKind::Enum(&["off", "on", "regress"]),
        context: GucContext::User,
        description: "Force plans to use parallel query where possible.",
    },
    GucDef {
        name: "constraint_exclusion",
        default_value: "partition",
        kind: GucKind::Enum(&["on", "off", "partition"]),
        context: GucContext::User,
        description: "Whether the planner uses constraints to skip scans.",
    },
    GucDef {
        name: "row_security",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether row-level security policies are applied.",
    },
    GucDef {
        name: "check_function_bodies",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether function bodies are checked at creation time.",
    },
    GucDef {
        name: "bytea_output",
        default_value: "hex",
        kind: GucKind::Enum(&["hex", "escape"]),
        context: GucContext::User,
        description: "Output format for bytea values.",
    },
    GucDef {
        name: "escape_string_warning",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Warn about backslashes in ordinary strings.",
    },
    GucDef {
        name: "quote_all_identifiers",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Always quote identifiers in output.",
    },
    GucDef {
        name: "array_nulls",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether NULL array elements are recognized in input.",
    },
    GucDef {
        name: "backslash_quote",
        default_value: "safe_encoding",
        kind: GucKind::Enum(&["safe_encoding", "on", "off"]),
        context: GucContext::User,
        description: "Whether a backslash may quote a quote in strings.",
    },
    GucDef {
        name: "transform_null_equals",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Treat expr = NULL as IS NULL.",
    },
    GucDef {
        name: "xmloption",
        default_value: "content",
        kind: GucKind::Enum(&["content", "document"]),
        context: GucContext::User,
        description: "Default XML parse option.",
    },
    GucDef {
        name: "session_replication_role",
        default_value: "origin",
        kind: GucKind::Enum(&["origin", "replica", "local"]),
        context: GucContext::Superuser,
        description: "Replication role of the current session.",
    },
    GucDef {
        name: "default_text_search_config",
        default_value: "pg_catalog.simple",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Text search configuration for unqualified calls.",
    },
    GucDef {
        name: "default_toast_compression",
        default_value: "pglz",
        kind: GucKind::Enum(&["pglz", "lz4"]),
        context: GucContext::User,
        description: "TOAST compression method for new values.",
    },
    GucDef {
        name: "password_encryption",
        default_value: "scram-sha-256",
        kind: GucKind::Enum(&["scram-sha-256", "md5"]),
        context: GucContext::Superuser,
        description: "Algorithm used when hashing passwords.",
    },
    GucDef {
        name: "stats_fetch_consistency",
        default_value: "cache",
        kind: GucKind::Enum(&["none", "cache", "snapshot"]),
        context: GucContext::User,
        description: "Consistency of statistics fetches within a transaction.",
    },
    GucDef {
        name: "track_io_timing",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Superuser,
        description: "Time block I/O operations for statistics.",
    },
    GucDef {
        name: "from_collapse_limit",
        default_value: "8",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Maximum FROM items before subquery flattening stops.",
    },
    GucDef {
        name: "join_collapse_limit",
        default_value: "8",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Maximum joined relations before join order search stops.",
    },
    GucDef {
        name: "jit",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Allow just-in-time compilation of expressions.",
    },
    GucDef {
        name: "jit_above_cost",
        default_value: "100000",
        kind: GucKind::Real,
        context: GucContext::User,
        description: "Cost above which JIT compilation is considered.",
    },
    GucDef {
        name: "vacuum_cost_delay",
        default_value: "0",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Sleep between vacuum cost accounting periods, in ms.",
    },
    GucDef {
        name: "vacuum_cost_limit",
        default_value: "200",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Cost limit before a vacuum throttles.",
    },
    GucDef {
        name: "deadlock_timeout",
        default_value: "1000",
        kind: GucKind::Integer,
        context: GucContext::Superuser,
        description: "Time before deadlock detection, in ms.",
    },
    GucDef {
        name: "lock_timeout",
        default_value: "0",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Maximum wait for a lock, in ms (0 disables).",
    },
    GucDef {
        name: "idle_in_transaction_session_timeout",
        default_value: "0",
        kind: GucKind::Integer,
        context: GucContext::User,
        description: "Maximum idle time inside a transaction, in ms.",
    },
    GucDef {
        name: "default_transaction_read_only",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether new transactions are read-only by default.",
    },
    GucDef {
        name: "transaction_read_only",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether the current transaction is read-only.",
    },
    GucDef {
        name: "default_transaction_deferrable",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether new serializable transactions are deferrable.",
    },
    GucDef {
        name: "transaction_deferrable",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether the current transaction is deferrable.",
    },
    GucDef {
        name: "allow_copy_program",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Superuser,
        description: "Allows COPY ... PROGRAM.",
    },
    GucDef {
        name: "lc_messages",
        default_value: "C",
        kind: GucKind::String,
        context: GucContext::Superuser,
        description: "Locale used for message text.",
    },
    GucDef {
        name: "lc_monetary",
        default_value: "C",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Locale used for money formatting.",
    },
    GucDef {
        name: "lc_numeric",
        default_value: "C",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Locale used for number formatting.",
    },
    GucDef {
        name: "lc_time",
        default_value: "C",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Locale used for date/time formatting.",
    },
    GucDef {
        name: "timezone_abbreviations",
        default_value: "Default",
        kind: GucKind::String,
        context: GucContext::User,
        description: "Time zone abbreviation file.",
    },
    GucDef {
        name: "block_size",
        default_value: "8192",
        kind: GucKind::Integer,
        context: GucContext::Internal,
        description: "Size of a disk block, in bytes.",
    },
    GucDef {
        name: "segment_size",
        default_value: "1048576",
        kind: GucKind::Integer,
        context: GucContext::Internal,
        description: "Number of blocks per relation segment.",
    },
    GucDef {
        name: "wal_block_size",
        default_value: "8192",
        kind: GucKind::Integer,
        context: GucContext::Internal,
        description: "Size of a WAL block, in bytes.",
    },
    GucDef {
        name: "wal_segment_size",
        default_value: "16777216",
        kind: GucKind::Integer,
        context: GucContext::Internal,
        description: "Size of a WAL segment, in bytes.",
    },
    GucDef {
        name: "max_index_keys",
        default_value: "32",
        kind: GucKind::Integer,
        context: GucContext::Internal,
        description: "Maximum number of columns in an index.",
    },
    GucDef {
        name: "data_checksums",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Internal,
        description: "Whether data page checksums are enabled.",
    },
    GucDef {
        name: "in_hot_standby",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::Internal,
        description: "Whether the server is a hot standby.",
    },
    GucDef {
        name: "enable_indexonlyscan",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_memoize",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_incremental_sort",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_parallel_hash",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_partitionwise_join",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_partitionwise_aggregate",
        default_value: "off",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_tidscan",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_gathermerge",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "enable_parallel_append",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Accepted planner toggle (the planner chooses its own path).",
    },
    GucDef {
        name: "parallel_leader_participation",
        default_value: "on",
        kind: GucKind::Bool,
        context: GucContext::User,
        description: "Whether the leader runs the plan alongside workers.",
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
    /// User-defined parameters such as `plpgsql.extra_warnings`.
    custom: BTreeMap<String, GucEntry>,
    /// Values saved by `SET LOCAL`, restored at the end of the transaction.
    local: BTreeMap<&'static str, GucEntry>,
    /// Originals of custom parameters touched by `SET LOCAL`; `None` means
    /// the parameter did not exist before.
    custom_local: BTreeMap<String, Option<GucEntry>>,
    /// Monotonic counter bumped after every successful value or source change.
    generation: u64,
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
        Self {
            entries,
            custom: BTreeMap::new(),
            local: BTreeMap::new(),
            custom_local: BTreeMap::new(),
            generation: 0,
        }
    }

    /// Returns a version number that changes whenever a parameter value or
    /// source changes through [`Self::set`], [`Self::set_local`],
    /// [`Self::reset`], [`Self::reset_all`] or [`Self::end_local_scope`].
    ///
    /// Failed mutations and reads do not change the generation.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Records that a successful mutation changed the map.
    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// Normalizes a user-defined parameter name (`class.name`).
    ///
    /// PostgreSQL allows any two-part name containing a dot. The parser
    /// reports dotted names as space-separated parts, so spaces are folded to
    /// dots after known parameters have been ruled out.
    #[must_use]
    pub fn custom_name(raw: &str) -> Option<String> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let dotted = if lower.contains('.') {
            lower
        } else {
            let words: Vec<&str> = lower.split_whitespace().collect();
            if words.len() < 2 {
                return None;
            }
            words.join(".")
        };
        let mut parts = dotted.split('.');
        let first = parts.next()?;
        let second = parts.next()?;
        if first.is_empty() || second.is_empty() {
            return None;
        }
        Some(dotted)
    }

    /// Whether a `SET LOCAL` value is waiting to be restored.
    #[must_use]
    pub fn has_local_scope(&self) -> bool {
        !self.local.is_empty()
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
            "tx_isolation" => "transaction_isolation",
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
        if let Some(canonical) = Self::canonical_name(name) {
            return self
                .entries
                .get(canonical)
                .map(|entry| entry.value.as_str());
        }
        let custom = Self::custom_name(name)?;
        self.custom.get(&custom).map(|entry| entry.value.as_str())
    }

    /// Returns the source of a parameter's current value.
    #[must_use]
    pub fn source(&self, name: &str) -> Option<GucSource> {
        if let Some(canonical) = Self::canonical_name(name) {
            return self.entries.get(canonical).map(|entry| entry.source);
        }
        let custom = Self::custom_name(name)?;
        self.custom.get(&custom).map(|entry| entry.source)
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
        let def = match definition_of(name) {
            Ok(def) => def,
            Err(error) => {
                if let Some(custom) = Self::custom_name(name) {
                    self.custom_local.remove(&custom);
                    self.custom.insert(
                        custom,
                        GucEntry {
                            value: value.to_owned(),
                            source,
                        },
                    );
                    self.bump_generation();
                    return Ok(());
                }
                return Err(error);
            }
        };
        if !can_set(def, source) {
            return Err(GucError::ReadOnly {
                name: def.name.to_owned(),
            });
        }
        let value = validate(def, value)?;
        if source == GucSource::Session {
            // A plain SET after SET LOCAL keeps its value past the transaction.
            self.local.remove(def.name);
        }
        if let Some(entry) = self.entries.get_mut(def.name) {
            entry.value = value;
            entry.source = source;
        }
        self.bump_generation();
        Ok(())
    }

    /// Sets a parameter for the rest of the current transaction.
    ///
    /// The previous value is remembered once per parameter and restored by
    /// [`end_local_scope`](Self::end_local_scope), matching `SET LOCAL`.
    ///
    /// # Errors
    ///
    /// Same as [`set`](Self::set).
    pub fn set_local(&mut self, name: &str, value: &str) -> Result<(), GucError> {
        let def = match definition_of(name) {
            Ok(def) => def,
            Err(error) => {
                if let Some(custom) = Self::custom_name(name) {
                    let previous = self.custom.get(&custom).cloned();
                    self.custom_local.entry(custom.clone()).or_insert(previous);
                    self.custom.insert(
                        custom,
                        GucEntry {
                            value: value.to_owned(),
                            source: GucSource::Session,
                        },
                    );
                    self.bump_generation();
                    return Ok(());
                }
                return Err(error);
            }
        };
        if !can_set(def, GucSource::Session) {
            return Err(GucError::ReadOnly {
                name: def.name.to_owned(),
            });
        }
        let value = validate(def, value)?;
        if let Some(current) = self.entries.get(def.name)
            && !self.local.contains_key(def.name)
        {
            self.local.insert(def.name, current.clone());
        }
        if let Some(entry) = self.entries.get_mut(def.name) {
            entry.value = value;
            entry.source = GucSource::Session;
        }
        self.bump_generation();
        Ok(())
    }

    /// Restores every value saved by `SET LOCAL` and clears the local scope.
    ///
    /// Called when a transaction block ends, whether it commits or rolls back.
    pub fn end_local_scope(&mut self) {
        let mut restored = false;
        for (name, saved) in std::mem::take(&mut self.local) {
            if let Some(entry) = self.entries.get_mut(name) {
                *entry = saved;
                restored = true;
            }
        }
        for (name, saved) in std::mem::take(&mut self.custom_local) {
            restored = true;
            match saved {
                Some(entry) => {
                    self.custom.insert(name, entry);
                }
                None => {
                    self.custom.remove(&name);
                }
            }
        }
        if restored {
            self.bump_generation();
        }
    }

    /// Restores a parameter's compiled-in default.
    ///
    /// # Errors
    ///
    /// Same as [`set`](Self::set), except that the default always validates.
    pub fn reset(&mut self, name: &str, source: GucSource) -> Result<(), GucError> {
        let def = match definition_of(name) {
            Ok(def) => def,
            Err(error) => {
                if let Some(custom) = Self::custom_name(name) {
                    self.custom_local.remove(&custom);
                    self.custom.remove(&custom);
                    self.bump_generation();
                    return Ok(());
                }
                return Err(error);
            }
        };
        if !can_set(def, source) {
            return Err(GucError::ReadOnly {
                name: def.name.to_owned(),
            });
        }
        if source == GucSource::Session {
            self.local.remove(def.name);
        }
        if let Some(entry) = self.entries.get_mut(def.name) {
            entry.value = def.default_value.to_owned();
            entry.source = GucSource::Default;
        }
        self.bump_generation();
        Ok(())
    }

    /// Restores all known parameters to their defaults and clears custom ones.
    ///
    /// Parameters that cannot be reset from `source` are left unchanged.
    pub fn reset_all(&mut self, source: GucSource) {
        for def in GUC_DEFINITIONS {
            let _ = self.reset(def.name, source);
        }
        self.custom.clear();
        self.custom_local.clear();
        if source == GucSource::Session {
            self.local.clear();
        }
        self.bump_generation();
    }

    /// Iterates over all parameters (known and custom) in name order.
    pub fn settings(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut all: Vec<(&str, &str)> = self
            .entries
            .iter()
            .map(|(name, entry)| (*name, entry.value.as_str()))
            .collect();
        all.extend(
            self.custom
                .iter()
                .map(|(name, entry)| (name.as_str(), entry.value.as_str())),
        );
        all.sort_by(|left, right| left.0.cmp(right.0));
        all.into_iter()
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
            let parsed = parse_integer(def.name, value)
                .ok_or_else(|| invalid(Some("Value must be an integer.".to_owned())))?;
            if parsed < 0 && !matches!(def.name, "extra_float_digits") {
                return Err(invalid(Some("Value must not be negative.".to_owned())));
            }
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
        GucKind::String => {
            if def.name == "search_path" {
                Ok(normalize_search_path(value))
            } else {
                Ok(value.to_owned())
            }
        }
    }
}

/// Parses an integer, accepting PostgreSQL's memory (`kB`, `MB`, ...) and time
/// (`ms`, `s`, `min`, ...) suffixes for the parameters that take them.
///
/// Memory values are stored in kB and time values in milliseconds.
fn parse_integer(name: &str, value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(parsed) = value.parse::<i64>() {
        return Some(parsed);
    }
    let split = value
        .find(|character: char| {
            !(character.is_ascii_digit() || character == '-' || character == '+')
        })
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number: i64 = number.parse().ok()?;
    let unit = unit.trim().to_ascii_lowercase();
    let multiplier = if is_time_parameter(name) {
        match unit.as_str() {
            "us" => return Some(number / 1000),
            "ms" => 1,
            "s" => 1_000,
            "min" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        }
    } else {
        match unit.as_str() {
            "b" => return Some(number / 1024),
            "kb" => 1,
            "mb" => 1_024,
            "gb" => 1_048_576,
            "tb" => 1_073_741_824,
            _ => return None,
        }
    };
    number.checked_mul(multiplier)
}

/// Whether a parameter is measured in milliseconds.
fn is_time_parameter(name: &str) -> bool {
    name.ends_with("_timeout")
        || matches!(
            name,
            "deadlock_timeout" | "vacuum_cost_delay" | "log_min_duration_statement"
        )
}

/// Canonicalizes a `search_path` value: comma-separated elements with single
/// spaces after commas and no surrounding whitespace.
fn normalize_search_path(value: &str) -> String {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in value.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                current.push(character);
            }
            ',' if !quoted => {
                parts.push(current.trim().to_owned());
                current.clear();
            }
            _ => current.push(character),
        }
    }
    parts.push(current.trim().to_owned());
    parts.retain(|part| !part.is_empty());
    parts.join(", ")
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
        assert_eq!(
            GucMap::canonical_name("tx_isolation"),
            Some("transaction_isolation")
        );
        assert_eq!(
            GucMap::canonical_name("transaction isolation"),
            Some("transaction_isolation")
        );
        assert_eq!(
            GucMap::canonical_name("default_transaction_isolation"),
            Some("default_transaction_isolation")
        );
        assert_eq!(GucMap::canonical_name("no_such_guc"), None);
    }

    #[test]
    fn common_client_gucs_have_sensible_defaults() {
        let gucs = GucMap::with_defaults();
        assert_eq!(gucs.get("transaction_isolation"), Some("read committed"));
        assert_eq!(gucs.get("tx_isolation"), Some("read committed"));
        assert_eq!(
            gucs.get("default_transaction_isolation"),
            Some("read committed")
        );
        assert_eq!(gucs.get("session_authorization"), Some(""));
        assert_eq!(gucs.get("standard_conforming_strings"), Some("on"));
        assert_eq!(gucs.get("TimeZone"), Some("UTC"));
        assert_eq!(gucs.get("DateStyle"), Some("ISO, MDY"));
        assert_eq!(gucs.get("integer_datetimes"), Some("on"));
        assert_eq!(gucs.get("IntervalStyle"), Some("postgres"));
        assert_eq!(gucs.get("application_name"), Some(""));
        assert_eq!(gucs.get("search_path"), Some("\"$user\", public"));
        assert_eq!(gucs.get("client_min_messages"), Some("notice"));
        assert_eq!(gucs.get("row_security"), Some("on"));
        assert_eq!(gucs.get("extra_float_digits"), Some("1"));
    }

    #[test]
    fn tx_isolation_alias_can_be_set_and_reset() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("tx_isolation", "serializable", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("transaction_isolation"), Some("serializable"));
        assert_eq!(gucs.get("tx_isolation"), Some("serializable"));
        gucs.reset("tx_isolation", GucSource::Session).unwrap();
        assert_eq!(gucs.get("transaction_isolation"), Some("read committed"));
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
    fn integer_values_accept_units() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("statement_timeout", "1s", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("statement_timeout"), Some("1000"));
        gucs.set("statement_timeout", "500ms", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("statement_timeout"), Some("500"));
        gucs.set("statement_timeout", "2min", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("statement_timeout"), Some("120000"));
        gucs.set("work_mem", "64MB", GucSource::Session).unwrap();
        assert_eq!(gucs.get("work_mem"), Some("65536"));
        gucs.set("work_mem", "1GB", GucSource::Session).unwrap();
        assert_eq!(gucs.get("work_mem"), Some("1048576"));
        assert!(matches!(
            gucs.set("work_mem", "12parsecs", GucSource::Session),
            Err(GucError::InvalidValue { .. })
        ));
        assert!(matches!(
            gucs.set("statement_timeout", "-1s", GucSource::Session),
            Err(GucError::InvalidValue { .. })
        ));
    }

    #[test]
    fn search_path_is_canonicalized() {
        let mut gucs = GucMap::with_defaults();
        gucs.set(
            "search_path",
            " public ,  pg_catalog , \"$user\" ",
            GucSource::Session,
        )
        .unwrap();
        assert_eq!(
            gucs.get("search_path"),
            Some("public, pg_catalog, \"$user\"")
        );
        gucs.set("search_path", "", GucSource::Session).unwrap();
        assert_eq!(gucs.get("search_path"), Some(""));
    }

    #[test]
    fn set_local_is_restored_at_transaction_end() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("application_name", "before", GucSource::Session)
            .unwrap();
        gucs.set_local("application_name", "inside").unwrap();
        assert_eq!(gucs.get("application_name"), Some("inside"));
        assert!(gucs.has_local_scope());
        gucs.end_local_scope();
        assert_eq!(gucs.get("application_name"), Some("before"));
        assert!(!gucs.has_local_scope());
    }

    #[test]
    fn plain_set_after_set_local_survives() {
        let mut gucs = GucMap::with_defaults();
        gucs.set_local("application_name", "local").unwrap();
        gucs.set("application_name", "session", GucSource::Session)
            .unwrap();
        gucs.end_local_scope();
        assert_eq!(gucs.get("application_name"), Some("session"));
    }

    #[test]
    fn generation_tracks_every_successful_mutation() {
        let mut gucs = GucMap::with_defaults();
        let initial = gucs.generation();

        // Reads do not invalidate cached snapshots.
        let _ = gucs.get("work_mem");
        let _ = gucs.settings().count();
        assert_eq!(gucs.generation(), initial);

        // Failed validation and unknown parameters do not bump either.
        assert!(
            gucs.set("work_mem", "not-a-size", GucSource::Session)
                .is_err()
        );
        assert!(
            gucs.set("not_a_known_guc", "1", GucSource::Session)
                .is_err()
        );
        assert_eq!(gucs.generation(), initial);

        gucs.set("work_mem", "64MB", GucSource::Session).unwrap();
        let after_set = gucs.generation();
        assert!(after_set > initial);

        gucs.set_local("work_mem", "128MB").unwrap();
        let after_local = gucs.generation();
        assert!(after_local > after_set);

        // Ending a local scope restores the saved value and must invalidate.
        gucs.end_local_scope();
        assert!(gucs.generation() > after_local);
        assert_eq!(gucs.get("work_mem"), Some("65536"));

        gucs.reset("work_mem", GucSource::Session).unwrap();
        assert!(gucs.generation() > after_local);

        // A no-op local-scope end does not need to invalidate.
        let before_noop_end = gucs.generation();
        gucs.end_local_scope();
        assert_eq!(gucs.generation(), before_noop_end);

        // Custom parameters participate in the same generation.
        let before_custom = gucs.generation();
        gucs.set("myapp.setting", "on", GucSource::Session).unwrap();
        assert!(gucs.generation() > before_custom);
        gucs.reset("myapp.setting", GucSource::Session).unwrap();
        assert!(gucs.generation() > before_custom);

        // reset_all always moves the generation.
        let before_reset_all = gucs.generation();
        gucs.reset_all(GucSource::Session);
        assert!(gucs.generation() > before_reset_all);
    }

    #[test]
    fn custom_parameters_round_trip() {
        let mut gucs = GucMap::with_defaults();
        gucs.set("plpgsql.extra_warnings", "all", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("plpgsql.extra_warnings"), Some("all"));
        assert_eq!(gucs.get("plpgsql extra_warnings"), Some("all"));
        assert!(
            gucs.settings()
                .any(|(name, _)| name == "plpgsql.extra_warnings")
        );
        gucs.set_local("plpgsql.extra_warnings", "none").unwrap();
        assert_eq!(gucs.get("plpgsql.extra_warnings"), Some("none"));
        gucs.end_local_scope();
        assert_eq!(gucs.get("plpgsql.extra_warnings"), Some("all"));
        gucs.reset("plpgsql.extra_warnings", GucSource::Session)
            .unwrap();
        assert_eq!(gucs.get("plpgsql.extra_warnings"), None);
        // A single unknown word is not a valid custom parameter.
        assert!(gucs.set("nope", "1", GucSource::Session).is_err());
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
