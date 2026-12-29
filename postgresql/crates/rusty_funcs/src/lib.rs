//! Built-in functions, aggregates and the registry that resolves them for
//! Rusty PostgreSQL.
//!
//! The crate mirrors the parts of PostgreSQL's `pg_proc` that the executor
//! needs:
//!
//! * [`FunctionDef`] is one catalog row: OID, name, argument and result type
//!   OIDs, [`FunctionKind`], [`Volatility`], strictness and an
//!   [`Implementation`].
//! * [`Registry`] stores definitions and resolves a call by function name and
//!   argument type OIDs. An exact signature match wins; otherwise the
//!   cheapest chain of implicit casts is chosen (integer widening, then
//!   `numeric`, then floating point, and finally `text`).
//! * [`cast`] performs explicit conversions between the core
//!   [`rusty_types::Datum`] types.
//! * [`AggregateState`] is the init/accumulate/finalize state machine behind
//!   `count`, `sum`, `avg`, `min`, `max`, `bool_and`, `bool_or`,
//!   `string_agg`, `jsonb_agg`, `array_agg` and `range_agg`.
//! * [`FuncError`] reports failures with PostgreSQL-style messages and
//!   SQLSTATE codes.
//!
//! Scalar implementations cover integer, numeric and floating-point
//! arithmetic (with overflow and division-by-zero checks), comparisons,
//! boolean logic, the common text functions, and basic date/time arithmetic
//! and field extraction. Pattern matching (`LIKE`, `ILIKE`, `SIMILAR TO` and
//! the POSIX regex operators) is backed by `rusty_regex` and `rusty_encoding`,
//! encoding conversion, case folding and Unicode normalization by
//! `rusty_encoding`, and JSONB operators by `rusty_types`. Range and
//! multirange constructors, accessors and operators, UUID generation and
//! comparison, network address functions, array manipulation, text search,
//! money arithmetic and XML validation are built on `rusty_types`' value
//! types. Statistical, ordered-set, bitwise and JSON aggregates are provided
//! by [`AggregateState`], alongside the standard mathematical functions
//! (`abs`, rounding, `sqrt`, `cbrt`, `exp`, `ln`, `log`, `power`, `sign`,
//! `scale`, `pi`, trigonometric and hyperbolic functions) and helpers such as
//! `gcd`, `factorial`, `width_bucket`, `degrees` and `radians`. JSONPath evaluation,
//! type-input validation, type-name introspection, series generation and a
//! seeded pseudo-random generator complete the built-in set, together with
//! JSON constructors, human-readable size formatting and `pg_lsn`/`xid8`
//! support. SQL/JSON constructor and JSONPath query functions, including the
//! `jsonb_*` forms, are registered as well.
//!
//! ## Example
//!
//! ```
//! use rusty_funcs::Registry;
//! use rusty_types::datum::Datum;
//! use rusty_types::oid::OID_INT4;
//!
//! let registry = Registry::bootstrap();
//! let sum = registry.call("int4pl", &[Datum::Int4(2), Datum::Int4(3)]).unwrap();
//! assert_eq!(sum, Datum::Int4(5));
//! assert!(registry.lookup("int4pl", &[OID_INT4, OID_INT4]).is_ok());
//! ```
//!
//! ## Limitations
//!
//! Window functions are recognized but not executed, and set-returning
//! functions cannot be represented: `regexp_matches` returns
//! [`FuncError::Unsupported`], while the JSONB and array set-returning
//! functions return their whole result as one array. `age` approximates
//! calendar borrowing instead of reproducing every edge case of PostgreSQL's
//! `timestamp_age`. Global `regexp_replace` searches the remaining suffix, so
//! `^` anchors apply to each suffix rather than only to the start of the
//! input. Range operators are registered within one family: a range and a
//! multirange cannot be mixed in one operator call. Arrays carry no dimension
//! metadata, so lower bounds are always 1 and multidimensional bounds come
//! from nesting alone; `pg_typeof` infers an array's element type from its
//! first non-null element. `array_fill` is unsupported, `array_shuffle`
//! deterministically reverses instead of shuffling, and `macaddr8` is
//! unsupported. `quote_ident` uses a subset of PostgreSQL's keyword list, and
//! `to_char` implements a basic template subset. `ts_headline`, `xmlconcat`,
//! `xpath` and `cash_words` report [`FuncError::Unsupported`]. XML content
//! well-formedness is checked by
//! wrapping the text in a synthetic root element. Statistical aggregates
//! accumulate in `f64`; `numeric` results are rendered to 16 fractional
//! digits, and the percentile aggregates take `(value, fraction)` as two
//! ordinary arguments rather than PostgreSQL's `WITHIN GROUP` syntax. Numeric
//! division still works on the `i128` fast path, so operands outside its range
//! report overflow. The JSONPath `@@` operator returns the first path result
//! only when it is boolean, so top-level path predicates are not evaluated. The
//! type-info functions cover the type OIDs this crate names, `format_type`
//! reports an error for an unregistered OID, and `pg_input_error_info` has no
//! detail text to return. Series generation materializes its result and is
//! capped, and the pseudo-random generator is a seeded xorshift intended for
//! reproducible tests rather than cryptographic use. `pg_relation_size` and
//! `pg_tablespace_size` return `NULL` because storage is owned by the server,
//! `pg_column_size` estimates varlena widths, and `pg_size_pretty(numeric)`
//! rounds to a bigint first. `row_to_json` renders arrays as JSON arrays
//! because no record type carries field names, and the `json_object` forms
//! accept text arrays. `pg_lsn` arithmetic is limited to the unsigned 64-bit
//! log sequence range, and `pg_current_xact_id` returns `NULL` because
//! transaction IDs are server-owned. SQL/JSON options are encoded in function
//! names rather than a clause parser: `json_array` uses `NULL ON NULL`,
//! `json_array_absent_on_null` uses `ABSENT ON NULL`,
//! `json_object` enforces unique keys, and the `jsonb_*` variants select
//! `RETURNING jsonb`. The `_tz` JSONPath variants are timezone-agnostic, JSON
//! path queries return arrays instead of rows, and duplicate-key errors use
//! SQLSTATE `22023`. JSON record conversion functions resolve their target
//! fields from composite types and from column definition lists in `FROM`
//! aliases; composite values are carried as PostgreSQL composite text.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod advisory;
mod aggregate;
mod aggregate_support;
mod arg_names;
mod arithmetic;
mod array;
mod bitstring;
mod brin;
mod btree;
mod index_support;
mod remaining_support;
mod builtins;
mod cast;
mod catalog;
pub mod catalog_extras;
mod codec;
mod compare;
mod in_range;
mod datetime;
mod encoding;
mod error;
mod file_funcs;
mod function;
mod geometry;
mod hash;
mod hooks;
mod introspect;
mod introspection;
mod json_query;
mod json_record;
mod jsonb;
mod jsonpath;
mod keywords;
mod large_object;
mod math;
mod misc;
mod money;
mod network;
mod numeric_ops;
mod oid_names;
pub mod origin;
mod pattern;
mod pg_catalog_intro;
mod privilege;
mod range;
mod record;
mod registry;
pub mod replication;
mod sequence;
mod session;
mod session_context;
mod snapshot;
mod sha2;
mod size;
mod stat_funcs;
mod stat_helpers;
mod support;
pub mod stats;
mod text;
mod textsearch;
mod textsearch_state;
mod trigger_funcs;
mod type_casts;
mod typeinfo;
mod typeio_binary;
mod typeio_funcs;
mod uuid;
mod wal;
mod xml;

pub use aggregate::{AggregateKind, AggregateState};
pub use arg_names::function_arg_names;
pub use cast::{cast, cast_with_typmod};
pub use error::FuncError;
pub use function::{FunctionDef, FunctionKind, Implementation, ScalarFn, Volatility, WindowKind};
pub use introspect::{CatalogIntrospectData, catalog_introspect, set_catalog_introspect, set_catalog_introspect_provider};
pub use introspection::{
    AclExplodedItem, AclProvider, ConfigEntry, ControlCheckpointInfo, ControlInitInfo,
    ControlRecoveryInfo, ControlSystemInfo, FileStat, TimezoneAbbrev, TimezoneName,
    control_checkpoint_info, control_init_info, control_recovery_info, explode_acl,
    interval_from_offset, prepared_statement_row, server_config_entries,
    session_setting_details, set_acl_provider, setting_detail_row, split_walfile_name,
    stat_file, timestamp_from_unix, timezone_abbrev_row, timezone_abbrevs,
    timezone_abbrevs_zone, timezone_name_row, timezone_names, visible_in_snapshot,
    wal_file_name_for,
};
pub use hooks::{
    DomainTypeResolver, EnumTypeResolver, RelationOidResolver, cast_to_domain,
    set_domain_type_resolver, set_enum_type_resolver, set_relation_oid_resolver,
};
pub use json_query::{
    JsonBehaviorKind, JsonFuncKind, JsonFuncOutcome, ResolvedJsonOutcome, eval_json_function,
    resolve_json_outcome,
};
pub use json_record::{
    JsonRecordKind, RecordField, RecordFieldType, eval_json_record, json_record_rows,
    populate_record_valid,
};
pub use oid_names::{OID_JSONB_ARRAY, OID_TEXT_ARRAY, type_name};
pub use privilege::{
    PrivilegeObject, PrivilegeProvider, PrivilegeProviderError, PrivilegeRequest, PrivilegeUser,
    set_privilege_provider,
};
pub use record::{RecordValue, record_fields};
pub use registry::{FIRST_BUILTIN_FUNCTION_OID, OID_ANY, Registry};
pub use textsearch_state::{
    TextSearchCatalog, TextSearchConfiguration, TextSearchDictionary, TextSearchParser,
    TextSearchProvider, TextSearchTemplate, all_configurations, configuration_by_oid,
    dictionary_by_oid, normalized_name, parser_by_oid, resolve_configuration_name,
    resolve_dictionary_name, resolve_parser_name, set_text_search_provider, text_search_catalog,
    token_type_id,
};
pub use sequence::{SequenceProvider, set_sequence_provider};
pub use session_context::{
    BackendControl, CursorInfo, NotifyProvider, PreparedStatementInfo, SessionContext, SettingDetail,
    data_directory, is_cancelled, session_context, set_cancel_flag, set_data_directory,
    set_session_context,
};
pub use snapshot::{
    TxidStatusProvider, current_snapshot_text, set_current_snapshot, set_txid_status_provider,
};
pub use stats::{
    DatabaseStat, RelationStat, SessionStat, StatsProvider, StatsSnapshot, set_stats_provider,
    stats_snapshot,
};
pub use stat_helpers::{
    RelationRef, StatHelperProvider, StatHelperRequest, set_stat_helper_provider,
};
pub use catalog_extras::{
    AttributeStatsArgs, CatalogExtrasProvider, CatalogExtrasRequest, EventTriggerCommand,
    EventTriggerContext, EventTriggerDroppedObject, RelationStatsArgs, RelationTarget,
    backup_in_progress, catalog_extras_provider, event_trigger_context,
    set_catalog_extras_provider, set_event_trigger_context,
};
