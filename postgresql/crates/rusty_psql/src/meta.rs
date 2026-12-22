//! Parsing of psql backslash meta-commands.
//!
//! Meta-commands are recognised only at the start of an input line (after
//! optional whitespace). The parser is independent of any connection so it can
//! be unit tested; [`crate::session`] executes the returned [`MetaCommand`] and
//! [`crate::catalog`] turns the catalog commands into SQL.

/// The relation kind listed by a `\d` variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationKind {
    /// Ordinary and partitioned tables (`\dt`).
    Table,
    /// Indexes (`\di`).
    Index,
    /// Sequences (`\ds`).
    Sequence,
    /// Views (`\dv`).
    View,
    /// Materialized views (`\dm`).
    MaterializedView,
}

impl RelationKind {
    /// The `pg_class.relkind` values selected for this kind.
    #[must_use]
    pub fn relkinds(self) -> &'static str {
        match self {
            Self::Table => "'r', 'p', 'f'",
            Self::Index => "'i', 'I'",
            Self::Sequence => "'S'",
            Self::View => "'v'",
            Self::MaterializedView => "'m'",
        }
    }
}

/// A parsed backslash command.
#[derive(Clone, Debug, PartialEq)]
pub enum MetaCommand {
    /// `\q`: leave psql.
    Quit,
    /// `\l[+]`: list databases.
    ListDatabases {
        /// Show extra columns.
        verbose: bool,
    },
    /// `\d` plus a relation-kind letter: list relations of one kind.
    ListRelations {
        /// Which relation kind to list.
        kind: RelationKind,
        /// Show extra columns.
        verbose: bool,
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\d[+] [name]`: describe relations, or list everything.
    Describe {
        /// Show extra columns.
        verbose: bool,
        /// Relation to describe; `None` lists all relations.
        name: Option<String>,
    },
    /// `\dn[+] [pattern]`: list schemas.
    ListSchemas {
        /// Show extra columns.
        verbose: bool,
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\du[+] [pattern]`: list roles.
    ListRoles {
        /// Show extra columns.
        verbose: bool,
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\df[+] [pattern]`: list functions.
    ListFunctions {
        /// Show extra columns.
        verbose: bool,
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\dx[+] [pattern]`: list extensions.
    ListExtensions {
        /// Show extra columns.
        verbose: bool,
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\dp` or `\z [pattern]`: list access privileges.
    ListPrivileges {
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\dd [pattern]`: list object descriptions.
    ListComments {
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\dT[+] [pattern]`: list data types.
    ListTypes {
        /// Show extra columns.
        verbose: bool,
        /// Optional client-side name filter.
        pattern: Option<String>,
    },
    /// `\c [database]`: reconnect, keeping host, port, user and password.
    Connect(Option<String>),
    /// `\conninfo`: show connection details.
    ConnectionInfo,
    /// `\encoding [encoding]`: show or change the client encoding.
    Encoding(Option<String>),
    /// `\pset [key [value]]`: show or change a printing option.
    Pset {
        /// Option name, if given.
        key: Option<String>,
        /// New value, if given.
        value: Option<String>,
    },
    /// `\x`: toggle expanded output.
    ToggleExpanded,
    /// `\timing`: toggle query timing.
    ToggleTiming,
    /// `\echo text`: print to standard output.
    Echo(String),
    /// `\qecho text`: print to the query output stream.
    QueryEcho(String),
    /// `\set [name [value]]`: set, unset or list variables.
    Set {
        /// Variable name, if given.
        name: Option<String>,
        /// Variable value; `None` unsets when a name is present.
        value: Option<String>,
    },
    /// `\unset name`: remove a variable.
    Unset(String),
    /// `\reset [name]`: remove one variable or all of them.
    Reset(Option<String>),
    /// `\i file`: execute a file.
    Include(String),
    /// `\ir file`: execute a file relative to the current script.
    IncludeRelative(String),
    /// `\o [file]`: redirect query output, or `-`/no argument for stdout.
    Output(Option<String>),
    /// `\g`: execute the current query buffer.
    Execute,
    /// `\gx`: execute with expanded output.
    ExecuteExpanded,
    /// `\gset [prefix]`: execute and store the single result row in variables.
    ExecuteSet(Option<String>),
    /// `\watch [seconds] [count]`: re-execute the current or last query.
    Watch {
        /// Delay between executions in seconds.
        seconds: Option<f64>,
        /// Number of executions; `None` uses the session limit.
        count: Option<u64>,
    },
    /// `\copy ...`: client-side COPY.
    Copy(String),
    /// `\password [user]`: change a role's password.
    Password(Option<String>),
    /// `\?`: show meta-command help.
    Help,
    /// `\h [name]`: show SQL help.
    HelpSql(String),
    /// `\lo_list`: list large objects.
    LoList,
    /// `\lo_import file`: import a large object.
    LoImport(String),
    /// `\lo_export oid file`: export a large object.
    LoExport(String),
    /// `\lo_unlink oid`: remove a large object.
    LoUnlink(String),
    /// Anything else, with the command text (for example `\foo`).
    Unknown(String),
}

/// Parses one input line as a meta-command.
///
/// Returns `None` when the line does not start with a backslash. A `+` after
/// the command name requests extra columns.
#[must_use]
pub fn parse_meta_command(line: &str) -> Option<MetaCommand> {
    let line = line.trim_start();
    let rest = line.strip_prefix('\\')?;
    if rest.starts_with('?') {
        return Some(MetaCommand::Help);
    }

    let name_len = rest
        .char_indices()
        .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_'))
        .map_or(rest.len(), |(index, _)| index);
    let name = &rest[..name_len];
    let mut tail = &rest[name_len..];
    let verbose = if let Some(without_plus) = tail.strip_prefix('+') {
        tail = without_plus;
        true
    } else {
        false
    };
    let argument = tail.trim();
    let optional = || {
        if argument.is_empty() {
            None
        } else {
            Some(argument.to_owned())
        }
    };

    let command = match name {
        "q" | "quit" => MetaCommand::Quit,
        "l" | "list" => MetaCommand::ListDatabases { verbose },
        "dt" => MetaCommand::ListRelations {
            kind: RelationKind::Table,
            verbose,
            pattern: optional(),
        },
        "di" => MetaCommand::ListRelations {
            kind: RelationKind::Index,
            verbose,
            pattern: optional(),
        },
        "ds" => MetaCommand::ListRelations {
            kind: RelationKind::Sequence,
            verbose,
            pattern: optional(),
        },
        "dv" => MetaCommand::ListRelations {
            kind: RelationKind::View,
            verbose,
            pattern: optional(),
        },
        "dm" => MetaCommand::ListRelations {
            kind: RelationKind::MaterializedView,
            verbose,
            pattern: optional(),
        },
        "d" => MetaCommand::Describe {
            verbose,
            name: optional(),
        },
        "dn" => MetaCommand::ListSchemas {
            verbose,
            pattern: optional(),
        },
        "du" => MetaCommand::ListRoles {
            verbose,
            pattern: optional(),
        },
        "df" => MetaCommand::ListFunctions {
            verbose,
            pattern: optional(),
        },
        "dx" => MetaCommand::ListExtensions {
            verbose,
            pattern: optional(),
        },
        "dp" | "z" => MetaCommand::ListPrivileges {
            pattern: optional(),
        },
        "dd" => MetaCommand::ListComments {
            pattern: optional(),
        },
        "dT" => MetaCommand::ListTypes {
            verbose,
            pattern: optional(),
        },
        "c" | "connect" => MetaCommand::Connect(optional()),
        "conninfo" => MetaCommand::ConnectionInfo,
        "encoding" => MetaCommand::Encoding(optional()),
        "pset" => parse_pset(argument),
        "x" => MetaCommand::ToggleExpanded,
        "timing" => MetaCommand::ToggleTiming,
        "echo" => MetaCommand::Echo(argument.to_owned()),
        "qecho" => MetaCommand::QueryEcho(argument.to_owned()),
        "set" => parse_set(argument),
        "unset" => MetaCommand::Unset(argument.to_owned()),
        "reset" => MetaCommand::Reset(optional()),
        "i" | "include" => MetaCommand::Include(argument.to_owned()),
        "ir" | "include_relative" => MetaCommand::IncludeRelative(argument.to_owned()),
        "o" | "out" => MetaCommand::Output(optional()),
        "g" => MetaCommand::Execute,
        "gx" => MetaCommand::ExecuteExpanded,
        "gset" => MetaCommand::ExecuteSet(optional()),
        "watch" => parse_watch(argument),
        "copy" => MetaCommand::Copy(argument.to_owned()),
        "password" => MetaCommand::Password(optional()),
        "h" | "help" => MetaCommand::HelpSql(argument.to_owned()),
        "lo" | "lo_list" => MetaCommand::LoList,
        "lo_import" => MetaCommand::LoImport(argument.to_owned()),
        "lo_export" => MetaCommand::LoExport(argument.to_owned()),
        "lo_unlink" => MetaCommand::LoUnlink(argument.to_owned()),
        _ => MetaCommand::Unknown(format!("\\{name}")),
    };
    Some(command)
}

fn parse_pset(argument: &str) -> MetaCommand {
    let mut parts = argument.splitn(2, char::is_whitespace);
    let key = parts
        .next()
        .filter(|part| !part.is_empty())
        .map(str::to_owned);
    let value = parts
        .next()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(unquote);
    MetaCommand::Pset { key, value }
}

fn parse_set(argument: &str) -> MetaCommand {
    let mut parts = argument.split_whitespace();
    let name = parts.next().map(str::to_owned);
    let value = if name.is_some() {
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() {
            None
        } else {
            Some(rest.join(" "))
        }
    } else {
        None
    };
    MetaCommand::Set { name, value }
}

fn parse_watch(argument: &str) -> MetaCommand {
    let mut parts = argument.split_whitespace();
    let seconds = parts.next().and_then(|part| part.parse().ok());
    let count = parts.next().and_then(|part| part.parse().ok());
    MetaCommand::Watch { seconds, count }
}

/// Removes one layer of matching single or double quotes.
fn unquote(value: &str) -> String {
    let value = value.trim();
    for quote in ['\'', '"'] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

/// Splits a relation reference into an optional schema and a relation name.
///
/// Unquoted parts are folded to lower case, as the server stores names.
/// Double-quoted parts keep their case and may contain dots; `""` inside a
/// quoted part is an escaped quote.
#[must_use]
pub fn parse_relation_name(input: &str) -> (Option<String>, String) {
    let input = input.trim();
    let mut in_quotes = false;
    let mut dot = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => dot = Some(index),
            _ => {}
        }
    }
    match dot {
        Some(index) => (
            Some(unquote_identifier(&input[..index])),
            unquote_identifier(&input[index + 1..]),
        ),
        None => (None, unquote_identifier(input)),
    }
}

fn unquote_identifier(part: &str) -> String {
    let part = part.trim();
    if part.len() >= 2 && part.starts_with('"') && part.ends_with('"') {
        part[1..part.len() - 1].replace("\"\"", "\"")
    } else {
        part.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_meta_line_is_none() {
        assert_eq!(parse_meta_command("SELECT 1;"), None);
        assert_eq!(parse_meta_command("  -- comment"), None);
    }

    #[test]
    fn quit_and_toggles() {
        assert_eq!(parse_meta_command("\\q"), Some(MetaCommand::Quit));
        assert_eq!(parse_meta_command("\\x"), Some(MetaCommand::ToggleExpanded));
        assert_eq!(
            parse_meta_command("\\timing"),
            Some(MetaCommand::ToggleTiming)
        );
    }

    #[test]
    fn list_databases_and_schemas() {
        assert_eq!(
            parse_meta_command("\\l"),
            Some(MetaCommand::ListDatabases { verbose: false })
        );
        assert_eq!(
            parse_meta_command("\\l+"),
            Some(MetaCommand::ListDatabases { verbose: true })
        );
        assert_eq!(
            parse_meta_command("\\dn foo"),
            Some(MetaCommand::ListSchemas {
                verbose: false,
                pattern: Some("foo".to_owned())
            })
        );
    }

    #[test]
    fn relation_list_variants() {
        let expected = [
            ("dt", RelationKind::Table),
            ("di", RelationKind::Index),
            ("ds", RelationKind::Sequence),
            ("dv", RelationKind::View),
            ("dm", RelationKind::MaterializedView),
        ];
        for (name, kind) in expected {
            assert_eq!(
                parse_meta_command(&format!("\\{name}")),
                Some(MetaCommand::ListRelations {
                    kind,
                    verbose: false,
                    pattern: None
                })
            );
        }
    }

    #[test]
    fn plus_and_pattern_on_relation_list() {
        assert_eq!(
            parse_meta_command("\\dt+ foo"),
            Some(MetaCommand::ListRelations {
                kind: RelationKind::Table,
                verbose: true,
                pattern: Some("foo".to_owned())
            })
        );
    }

    #[test]
    fn describe_with_and_without_name() {
        assert_eq!(
            parse_meta_command("\\d"),
            Some(MetaCommand::Describe {
                verbose: false,
                name: None
            })
        );
        assert_eq!(
            parse_meta_command("\\d+ \"My Table\""),
            Some(MetaCommand::Describe {
                verbose: true,
                name: Some("\"My Table\"".to_owned())
            })
        );
    }

    #[test]
    fn privileges_comments_and_types() {
        assert_eq!(
            parse_meta_command("\\dp"),
            Some(MetaCommand::ListPrivileges { pattern: None })
        );
        assert_eq!(
            parse_meta_command("\\z t"),
            Some(MetaCommand::ListPrivileges {
                pattern: Some("t".to_owned())
            })
        );
        assert_eq!(
            parse_meta_command("\\dd"),
            Some(MetaCommand::ListComments { pattern: None })
        );
        assert_eq!(
            parse_meta_command("\\dT+"),
            Some(MetaCommand::ListTypes {
                verbose: true,
                pattern: None
            })
        );
    }

    #[test]
    fn connect_and_encoding() {
        assert_eq!(
            parse_meta_command("\\c app"),
            Some(MetaCommand::Connect(Some("app".to_owned())))
        );
        assert_eq!(
            parse_meta_command("\\connect"),
            Some(MetaCommand::Connect(None))
        );
        assert_eq!(
            parse_meta_command("\\encoding UTF8"),
            Some(MetaCommand::Encoding(Some("UTF8".to_owned())))
        );
        assert_eq!(
            parse_meta_command("\\encoding"),
            Some(MetaCommand::Encoding(None))
        );
    }

    #[test]
    fn pset_forms() {
        assert_eq!(
            parse_meta_command("\\pset"),
            Some(MetaCommand::Pset {
                key: None,
                value: None
            })
        );
        assert_eq!(
            parse_meta_command("\\pset pager off"),
            Some(MetaCommand::Pset {
                key: Some("pager".to_owned()),
                value: Some("off".to_owned())
            })
        );
        assert_eq!(
            parse_meta_command("\\pset title 'hello world'"),
            Some(MetaCommand::Pset {
                key: Some("title".to_owned()),
                value: Some("hello world".to_owned())
            })
        );
    }

    #[test]
    fn set_unset_reset() {
        assert_eq!(
            parse_meta_command("\\set foo bar baz"),
            Some(MetaCommand::Set {
                name: Some("foo".to_owned()),
                value: Some("bar baz".to_owned())
            })
        );
        assert_eq!(
            parse_meta_command("\\set foo"),
            Some(MetaCommand::Set {
                name: Some("foo".to_owned()),
                value: None
            })
        );
        assert_eq!(
            parse_meta_command("\\unset foo"),
            Some(MetaCommand::Unset("foo".to_owned()))
        );
        assert_eq!(
            parse_meta_command("\\reset"),
            Some(MetaCommand::Reset(None))
        );
        assert_eq!(
            parse_meta_command("\\reset foo"),
            Some(MetaCommand::Reset(Some("foo".to_owned())))
        );
    }

    #[test]
    fn include_forms() {
        assert_eq!(
            parse_meta_command("\\i some/file.sql"),
            Some(MetaCommand::Include("some/file.sql".to_owned()))
        );
        assert_eq!(
            parse_meta_command("\\ir other.sql"),
            Some(MetaCommand::IncludeRelative("other.sql".to_owned()))
        );
    }

    #[test]
    fn output_and_execute_forms() {
        assert_eq!(
            parse_meta_command("\\o out.txt"),
            Some(MetaCommand::Output(Some("out.txt".to_owned())))
        );
        assert_eq!(
            parse_meta_command("\\o -"),
            Some(MetaCommand::Output(Some("-".to_owned())))
        );
        assert_eq!(parse_meta_command("\\o"), Some(MetaCommand::Output(None)));
        assert_eq!(parse_meta_command("\\g"), Some(MetaCommand::Execute));
        assert_eq!(
            parse_meta_command("\\gx"),
            Some(MetaCommand::ExecuteExpanded)
        );
        assert_eq!(
            parse_meta_command("\\gset p_"),
            Some(MetaCommand::ExecuteSet(Some("p_".to_owned())))
        );
    }

    #[test]
    fn watch_arguments() {
        assert_eq!(
            parse_meta_command("\\watch"),
            Some(MetaCommand::Watch {
                seconds: None,
                count: None
            })
        );
        assert_eq!(
            parse_meta_command("\\watch 0.5 3"),
            Some(MetaCommand::Watch {
                seconds: Some(0.5),
                count: Some(3)
            })
        );
    }

    #[test]
    fn echo_variants() {
        assert_eq!(
            parse_meta_command("\\echo hello   world"),
            Some(MetaCommand::Echo("hello   world".to_owned()))
        );
        assert_eq!(
            parse_meta_command("\\qecho hi"),
            Some(MetaCommand::QueryEcho("hi".to_owned()))
        );
    }

    #[test]
    fn copy_password_and_help() {
        assert_eq!(
            parse_meta_command("\\copy t from 'a.txt' csv"),
            Some(MetaCommand::Copy("t from 'a.txt' csv".to_owned()))
        );
        assert_eq!(
            parse_meta_command("\\password alice"),
            Some(MetaCommand::Password(Some("alice".to_owned())))
        );
        assert_eq!(parse_meta_command("\\?"), Some(MetaCommand::Help));
        assert_eq!(
            parse_meta_command("\\h SELECT"),
            Some(MetaCommand::HelpSql("SELECT".to_owned()))
        );
    }

    #[test]
    fn large_object_stubs() {
        assert_eq!(parse_meta_command("\\lo_list"), Some(MetaCommand::LoList));
        assert_eq!(
            parse_meta_command("\\lo_import file"),
            Some(MetaCommand::LoImport("file".to_owned()))
        );
        assert_eq!(
            parse_meta_command("\\lo_unlink 42"),
            Some(MetaCommand::LoUnlink("42".to_owned()))
        );
    }

    #[test]
    fn unknown_command_keeps_its_name() {
        assert_eq!(
            parse_meta_command("\\nope"),
            Some(MetaCommand::Unknown("\\nope".to_owned()))
        );
    }

    #[test]
    fn relation_names_are_parsed_and_folded() {
        assert_eq!(
            parse_relation_name("public.Foo"),
            (Some("public".to_owned()), "foo".to_owned())
        );
        assert_eq!(
            parse_relation_name("\"My Table\""),
            (None, "My Table".to_owned())
        );
        assert_eq!(
            parse_relation_name("public.\"My.Table\""),
            (Some("public".to_owned()), "My.Table".to_owned())
        );
        assert_eq!(parse_relation_name("\"a\"\"b\""), (None, "a\"b".to_owned()));
    }
}
