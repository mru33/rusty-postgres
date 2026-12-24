//! Context for PL/pgSQL trigger functions.

use rusty_types::datum::Datum;

/// When a trigger fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerWhen {
    /// `BEFORE`.
    Before,
    /// `AFTER`.
    After,
    /// `INSTEAD OF`.
    InsteadOf,
}

impl TriggerWhen {
    /// Returns the `TG_WHEN` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "BEFORE",
            Self::After => "AFTER",
            Self::InsteadOf => "INSTEAD OF",
        }
    }
}

/// Whether a trigger fires once per row or once per statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerLevel {
    /// `FOR EACH ROW`.
    Row,
    /// `FOR EACH STATEMENT`.
    Statement,
}

impl TriggerLevel {
    /// Returns the `TG_LEVEL` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Row => "ROW",
            Self::Statement => "STATEMENT",
        }
    }
}

/// The statement that fired a trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerOp {
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `TRUNCATE`.
    Truncate,
}

impl TriggerOp {
    /// Returns the `TG_OP` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
        }
    }
}

/// The context of one trigger invocation.
///
/// The interpreter installs these values as variables in the trigger body:
/// `TG_NAME`, `TG_WHEN`, `TG_LEVEL`, `TG_OP`, `TG_RELID`, `TG_RELNAME`,
/// `TG_TABLE_NAME`, `TG_TABLE_SCHEMA`, `TG_NARGS` and `TG_ARGV`, plus the
/// `NEW` and `OLD` record variables when `new`/`old` are set. `TG_ARGV` is a
/// `text[]` array; this engine's arrays are one-based, so `TG_ARGV[1]` is the
/// first trigger argument where PostgreSQL uses `TG_ARGV[0]`.
///
/// A trigger's `WHEN` clause is evaluated by the server before the function is
/// called; this crate does not see it.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerContext {
    /// `TG_NAME`: trigger name.
    pub name: String,
    /// `TG_WHEN`: when the trigger fires.
    pub when: TriggerWhen,
    /// `TG_LEVEL`: row or statement level.
    pub level: TriggerLevel,
    /// `TG_OP`: firing operation.
    pub op: TriggerOp,
    /// `TG_RELID`: OID of the triggering relation.
    pub relid: u32,
    /// `TG_TABLE_NAME`: relation name.
    pub table_name: String,
    /// `TG_TABLE_SCHEMA`: relation schema.
    pub table_schema: String,
    /// `TG_ARGV`: text arguments given to the trigger.
    pub argv: Vec<String>,
    /// `OLD` row, for `UPDATE` and `DELETE` triggers.
    pub old: Option<Vec<(String, Datum)>>,
    /// `NEW` row, for `INSERT` and `UPDATE` triggers.
    pub new: Option<Vec<(String, Datum)>>,
}

impl TriggerContext {
    /// Creates a context with empty `TG_ARGV` and no `NEW`/`OLD` rows.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        when: TriggerWhen,
        level: TriggerLevel,
        op: TriggerOp,
        relid: u32,
        table_name: impl Into<String>,
        table_schema: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            when,
            level,
            op,
            relid,
            table_name: table_name.into(),
            table_schema: table_schema.into(),
            argv: Vec::new(),
            old: None,
            new: None,
        }
    }

    /// Sets `TG_ARGV`.
    #[must_use]
    pub fn with_argv(mut self, argv: Vec<String>) -> Self {
        self.argv = argv;
        self
    }

    /// Sets the `OLD` row.
    #[must_use]
    pub fn with_old(mut self, old: Vec<(String, Datum)>) -> Self {
        self.old = Some(old);
        self
    }

    /// Sets the `NEW` row.
    #[must_use]
    pub fn with_new(mut self, new: Vec<(String, Datum)>) -> Self {
        self.new = Some(new);
        self
    }
}
