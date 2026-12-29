//! Planner errors carrying PostgreSQL SQLSTATE codes.
//!
//! Every diagnostic the planner produces is a [`PlannerError`]. Each variant
//! maps to one [`SqlState`], so clients can react to the same five-character
//! codes they know from PostgreSQL:
//!
//! | Variant | SQLSTATE | PostgreSQL condition |
//! | --- | --- | --- |
//! | [`PlannerError::UndefinedTable`] | `42P01` | `undefined_table` |
//! | [`PlannerError::UndefinedColumn`] | `42703` | `undefined_column` |
//! | [`PlannerError::AmbiguousAlias`] | `42P09` | `ambiguous_alias` |
//! | [`PlannerError::AmbiguousColumn`] | `42702` | `ambiguous_column` |
//! | [`PlannerError::DuplicateAlias`] | `42712` | `duplicate_alias` |
//! | [`PlannerError::DuplicateColumn`] | `42701` | `duplicate_column` |
//! | [`PlannerError::UndefinedColumnOfRelation`] | `42703` | `undefined_column` |
//! | [`PlannerError::Message`] | as stored | any |
//! | [`PlannerError::TypeMismatch`] | `42804` | `datatype_mismatch` |
//! | [`PlannerError::Grouping`] | `42803` | `grouping_error` |
//! | [`PlannerError::InvalidColumnReference`] | `42P10` | `invalid_column_reference` |
//! | [`PlannerError::Unsupported`] | `0A000` | `feature_not_supported` |
//! | [`PlannerError::Syntax`] | `42601` | `syntax_error` |
//!
//! Positions are 1-based byte offsets into the original SQL text, taken from
//! the parser's spans, and are included in the [`Display`] output as
//! ` at character N` when known (PostgreSQL reports the position separately
//! from the primary message; concatenating them keeps this crate's errors
//! self-describing).

use std::fmt;

/// A PostgreSQL SQLSTATE code understood by the planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SqlState {
    /// `42P01`: a relation named in the query does not exist.
    UndefinedTable,
    /// `42703`: a column named in the query does not exist.
    UndefinedColumn,
    /// `42P09`: a table alias is ambiguous.
    AmbiguousAlias,
    /// `42702`: a column reference is ambiguous.
    AmbiguousColumn,
    /// `42712`: the same table alias is used twice.
    DuplicateAlias,
    /// `42701`: the same column is named twice.
    DuplicateColumn,
    /// `42804`: an expression cannot be coerced to the required type.
    DatatypeMismatch,
    /// `42803`: grouping error (aggregate misuse or ungrouped column).
    GroupingError,
    /// `42P10`: invalid column reference (for example a bad ordinal).
    InvalidColumnReference,
    /// `42P20`: windowing error (window function in the wrong clause).
    WindowingError,
    /// `42704`: an object referenced by name does not exist.
    UndefinedObject,
    /// `42883`: a function with the given name and argument types does not
    /// exist.
    UndefinedFunction,
    /// `42809`: an object is of the wrong kind for the requested operation.
    WrongObjectType,
    /// `22P02`: malformed text representation, for example invalid JSON or a
    /// malformed literal cast.
    InvalidTextRepresentation,
    /// `58P01`: a server-side file or directory could not be opened.
    UndefinedFile,
    /// `22023`: a function argument value is invalid.
    InvalidParameterValue,
    /// `22004`: a value required to be non-null was null.
    NullValueNotAllowed,
    /// `0A000`: the feature is not implemented by this planner.
    FeatureNotSupported,
    /// `42601`: malformed statement.
    SyntaxError,
    /// `42710`: an object being created already exists.
    DuplicateObject,
    /// `42602`: an identifier contains invalid characters or is too short.
    InvalidName,
    /// `55006`: an object is in use by another process.
    ObjectInUse,
    /// `55000`: an object is not in a state that allows the operation.
    ObjectNotInPrerequisiteState,
    /// `39P03`: an event trigger helper function was called outside the
    /// matching event trigger event.
    EventTriggerProtocolViolated,
}

impl SqlState {
    /// Returns the five-character SQLSTATE code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::UndefinedTable => "42P01",
            Self::UndefinedColumn => "42703",
            Self::AmbiguousAlias => "42P09",
            Self::AmbiguousColumn => "42702",
            Self::DuplicateAlias => "42712",
            Self::DuplicateColumn => "42701",
            Self::DatatypeMismatch => "42804",
            Self::GroupingError => "42803",
            Self::InvalidColumnReference => "42P10",
            Self::WindowingError => "42P20",
            Self::UndefinedObject => "42704",
            Self::UndefinedFunction => "42883",
            Self::WrongObjectType => "42809",
            Self::InvalidTextRepresentation => "22P02",
            Self::UndefinedFile => "58P01",
            Self::InvalidParameterValue => "22023",
            Self::NullValueNotAllowed => "22004",
            Self::FeatureNotSupported => "0A000",
            Self::SyntaxError => "42601",
            Self::DuplicateObject => "42710",
            Self::InvalidName => "42602",
            Self::ObjectInUse => "55006",
            Self::ObjectNotInPrerequisiteState => "55000",
            Self::EventTriggerProtocolViolated => "39P03",
        }
    }

    /// Returns the symbolic PostgreSQL condition name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UndefinedTable => "undefined_table",
            Self::UndefinedColumn => "undefined_column",
            Self::AmbiguousAlias => "ambiguous_alias",
            Self::AmbiguousColumn => "ambiguous_column",
            Self::DuplicateAlias => "duplicate_alias",
            Self::DuplicateColumn => "duplicate_column",
            Self::DatatypeMismatch => "datatype_mismatch",
            Self::GroupingError => "grouping_error",
            Self::InvalidColumnReference => "invalid_column_reference",
            Self::WindowingError => "windowing_error",
            Self::UndefinedObject => "undefined_object",
            Self::UndefinedFunction => "undefined_function",
            Self::WrongObjectType => "wrong_object_type",
            Self::InvalidTextRepresentation => "invalid_text_representation",
            Self::UndefinedFile => "undefined_file",
            Self::InvalidParameterValue => "invalid_parameter_value",
            Self::NullValueNotAllowed => "null_value_not_allowed",
            Self::FeatureNotSupported => "feature_not_supported",
            Self::SyntaxError => "syntax_error",
            Self::DuplicateObject => "duplicate_object",
            Self::InvalidName => "invalid_name",
            Self::ObjectInUse => "object_in_use",
            Self::ObjectNotInPrerequisiteState => "object_not_in_prerequisite_state",
            Self::EventTriggerProtocolViolated => "event_trigger_protocol_violated",
        }
    }
}

/// An error produced while analyzing, rewriting or planning a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannerError {
    /// A relation (or `FROM` alias) could not be resolved.
    UndefinedTable {
        /// The name that was looked up.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A column could not be resolved.
    UndefinedColumn {
        /// The column name that was looked up.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A table alias matches more than one `FROM` entry.
    AmbiguousAlias {
        /// The alias.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// An unqualified column name exists in more than one `FROM` entry.
    AmbiguousColumn {
        /// The column name.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// The same table alias was used twice in one `FROM` clause.
    DuplicateAlias {
        /// The alias.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// The same target column was named twice.
    DuplicateColumn {
        /// The column name.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A column of a named relation could not be resolved (for example an
    /// `INSERT` column list or an `UPDATE` `SET` target).
    UndefinedColumnOfRelation {
        /// The column name that was looked up.
        name: String,
        /// The relation that was searched.
        relation: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A PostgreSQL-style diagnostic that has no dedicated variant.
    Message {
        /// The SQLSTATE to report.
        sqlstate: SqlState,
        /// The primary message text.
        message: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// An expression has a type that cannot be coerced to the required one.
    TypeMismatch {
        /// Description of the mismatch.
        message: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A grouping rule was violated (aggregate in `WHERE`, ungrouped column).
    Grouping {
        /// Description of the problem.
        message: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A column reference is invalid in its context (bad ordinal, too many
    /// column aliases, ...).
    InvalidColumnReference {
        /// Description of the problem.
        message: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A window function appears where SQL does not allow one.
    Window {
        /// Description of the problem.
        message: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// A named object (for example a window name) does not exist.
    UndefinedObject {
        /// The name that was looked up.
        name: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// The construct is valid SQL but not implemented by this planner.
    Unsupported {
        /// The feature that is missing.
        feature: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
    /// The statement is malformed at the planning level.
    Syntax {
        /// Description of the problem.
        message: String,
        /// 1-based source position, when known.
        position: Option<usize>,
    },
}

impl PlannerError {
    /// Creates an [`PlannerError::UndefinedTable`] without a position.
    #[must_use]
    pub fn undefined_table(name: impl Into<String>) -> Self {
        Self::UndefinedTable {
            name: name.into(),
            position: None,
        }
    }

    /// Creates an [`PlannerError::UndefinedColumn`] without a position.
    #[must_use]
    pub fn undefined_column(name: impl Into<String>) -> Self {
        Self::UndefinedColumn {
            name: name.into(),
            position: None,
        }
    }

    /// Creates a [`PlannerError::Unsupported`] without a position.
    #[must_use]
    pub fn unsupported(feature: impl Into<String>) -> Self {
        Self::Unsupported {
            feature: feature.into(),
            position: None,
        }
    }

    /// Creates a [`PlannerError::Syntax`] without a position.
    #[must_use]
    pub fn syntax(message: impl Into<String>) -> Self {
        Self::Syntax {
            message: message.into(),
            position: None,
        }
    }

    /// Returns the SQLSTATE of this error.
    #[must_use]
    pub const fn sqlstate(&self) -> SqlState {
        match self {
            Self::UndefinedTable { .. } => SqlState::UndefinedTable,
            Self::UndefinedColumn { .. } => SqlState::UndefinedColumn,
            Self::AmbiguousAlias { .. } => SqlState::AmbiguousAlias,
            Self::AmbiguousColumn { .. } => SqlState::AmbiguousColumn,
            Self::DuplicateAlias { .. } => SqlState::DuplicateAlias,
            Self::DuplicateColumn { .. } => SqlState::DuplicateColumn,
            Self::UndefinedColumnOfRelation { .. } => SqlState::UndefinedColumn,
            Self::Message { sqlstate, .. } => *sqlstate,
            Self::TypeMismatch { .. } => SqlState::DatatypeMismatch,
            Self::Grouping { .. } => SqlState::GroupingError,
            Self::InvalidColumnReference { .. } => SqlState::InvalidColumnReference,
            Self::Window { .. } => SqlState::WindowingError,
            Self::UndefinedObject { .. } => SqlState::UndefinedObject,
            Self::Unsupported { .. } => SqlState::FeatureNotSupported,
            Self::Syntax { .. } => SqlState::SyntaxError,
        }
    }

    /// Returns the five-character SQLSTATE code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.sqlstate().code()
    }

    /// Returns the 1-based source position, when known.
    #[must_use]
    pub const fn position(&self) -> Option<usize> {
        match self {
            Self::UndefinedTable { position, .. }
            | Self::UndefinedColumn { position, .. }
            | Self::AmbiguousAlias { position, .. }
            | Self::AmbiguousColumn { position, .. }
            | Self::DuplicateAlias { position, .. }
            | Self::DuplicateColumn { position, .. }
            | Self::UndefinedColumnOfRelation { position, .. }
            | Self::Message { position, .. }
            | Self::TypeMismatch { position, .. }
            | Self::Grouping { position, .. }
            | Self::InvalidColumnReference { position, .. }
            | Self::Window { position, .. }
            | Self::UndefinedObject { position, .. }
            | Self::Unsupported { position, .. }
            | Self::Syntax { position, .. } => *position,
        }
    }

    /// Returns a copy of this error with `position` filled in.
    #[must_use]
    pub fn with_position(self, position: Option<usize>) -> Self {
        let position = position.or(self.position());
        match self {
            Self::UndefinedTable { name, .. } => Self::UndefinedTable { name, position },
            Self::UndefinedColumn { name, .. } => Self::UndefinedColumn { name, position },
            Self::AmbiguousAlias { name, .. } => Self::AmbiguousAlias { name, position },
            Self::AmbiguousColumn { name, .. } => Self::AmbiguousColumn { name, position },
            Self::DuplicateAlias { name, .. } => Self::DuplicateAlias { name, position },
            Self::DuplicateColumn { name, .. } => Self::DuplicateColumn { name, position },
            Self::UndefinedColumnOfRelation { name, relation, .. } => {
                Self::UndefinedColumnOfRelation {
                    name,
                    relation,
                    position,
                }
            }
            Self::Message {
                sqlstate, message, ..
            } => Self::Message {
                sqlstate,
                message,
                position,
            },
            Self::TypeMismatch { message, .. } => Self::TypeMismatch { message, position },
            Self::Grouping { message, .. } => Self::Grouping { message, position },
            Self::InvalidColumnReference { message, .. } => {
                Self::InvalidColumnReference { message, position }
            }
            Self::Window { message, .. } => Self::Window { message, position },
            Self::UndefinedObject { name, .. } => Self::UndefinedObject { name, position },
            Self::Unsupported { feature, .. } => Self::Unsupported { feature, position },
            Self::Syntax { message, .. } => Self::Syntax { message, position },
        }
    }
}

impl fmt::Display for PlannerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::UndefinedTable { name, .. } => format!("relation \"{name}\" does not exist"),
            Self::UndefinedColumn { name, .. } => format!("column \"{name}\" does not exist"),
            Self::AmbiguousAlias { name, .. } => {
                format!("table reference \"{name}\" is ambiguous")
            }
            Self::AmbiguousColumn { name, .. } => {
                format!("column reference \"{name}\" is ambiguous")
            }
            Self::DuplicateAlias { name, .. } => {
                format!("table name \"{name}\" specified more than once")
            }
            Self::DuplicateColumn { name, .. } => {
                format!("column \"{name}\" specified more than once")
            }
            Self::UndefinedColumnOfRelation { name, relation, .. } => {
                format!("column \"{name}\" of relation \"{relation}\" does not exist")
            }
            Self::TypeMismatch { message, .. }
            | Self::Grouping { message, .. }
            | Self::InvalidColumnReference { message, .. }
            | Self::Window { message, .. }
            | Self::Syntax { message, .. } => message.clone(),
            Self::Message { message, .. } => message.clone(),
            Self::UndefinedObject { name, .. } => format!("{name} does not exist"),
            Self::Unsupported { feature, .. } => format!("{feature} is not supported"),
        };
        f.write_str(&message)?;
        if let Some(position) = self.position() {
            write!(f, " at character {position}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PlannerError {}

#[cfg(test)]
mod tests {
    use super::{PlannerError, SqlState};
    use std::error::Error;

    #[test]
    fn sqlstate_codes_match_postgresql() {
        assert_eq!(SqlState::UndefinedTable.code(), "42P01");
        assert_eq!(SqlState::UndefinedColumn.code(), "42703");
        assert_eq!(SqlState::AmbiguousAlias.code(), "42P09");
        assert_eq!(SqlState::DatatypeMismatch.code(), "42804");
        assert_eq!(SqlState::FeatureNotSupported.code(), "0A000");
        assert_eq!(SqlState::AmbiguousAlias.name(), "ambiguous_alias");
    }

    #[test]
    fn errors_display_message_and_position() {
        let err = PlannerError::undefined_table("users").with_position(Some(15));
        assert_eq!(err.code(), "42P01");
        assert_eq!(err.position(), Some(15));
        assert_eq!(
            err.to_string(),
            "relation \"users\" does not exist at character 15"
        );
        assert!(err.source().is_none());
    }

    #[test]
    fn with_position_keeps_an_existing_position() {
        let err = PlannerError::undefined_column("id").with_position(Some(4));
        let err = err.with_position(None);
        assert_eq!(err.position(), Some(4));
    }
}
