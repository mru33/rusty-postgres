//! Parsing of psql backslash meta-commands.
//!
//! Meta-commands are recognised only at the start of an input line (after
//! optional whitespace). The parser is independent of any connection so it can
//! be unit tested; [`crate::session`] executes the returned [`MetaCommand`].

/// A parsed backslash command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetaCommand {
    /// `\q`: leave psql.
    Quit,
    /// `\l`: list databases.
    ListDatabases,
    /// `\dt [pattern]`: list tables.
    ListTables(Option<String>),
    /// `\d [relation]`: describe relations, or list everything.
    Describe(Option<String>),
    /// `\dn [pattern]`: list schemas.
    ListSchemas(Option<String>),
    /// `\du [pattern]`: list roles.
    ListRoles(Option<String>),
    /// `\df [pattern]`: list functions.
    ListFunctions(Option<String>),
    /// `\c [database]`: reconnect, keeping host, port, user and password.
    Connect(Option<String>),
    /// `\x`: toggle expanded output.
    ToggleExpanded,
    /// `\timing`: toggle query timing.
    ToggleTiming,
    /// `\echo text`: print text.
    Echo(String),
    /// `\i file`: execute a file.
    Include(String),
    /// `\set [name [value]]`: set, unset or list variables.
    Set(Option<String>, Option<String>),
    /// `\?`: show meta-command help.
    Help,
    /// `\conninfo`: show connection details.
    ConnectionInfo,
    /// Anything else, with the command text (for example `\foo`).
    Unknown(String),
}

/// Parses one input line as a meta-command.
///
/// Returns `None` when the line does not start with a backslash. A command
/// name may end in `+` (for example `\dt+`); the suffix is accepted and
/// ignored.
#[must_use]
pub fn parse_meta_command(line: &str) -> Option<MetaCommand> {
    let line = line.trim_start();
    let rest = line.strip_prefix('\\')?;
    if rest.starts_with('?') {
        return Some(MetaCommand::Help);
    }

    let name_len = rest
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_alphabetic())
        .map_or(rest.len(), |(index, _)| index);
    let name = &rest[..name_len];
    let argument = rest[name_len..].trim();
    let argument = argument.strip_prefix('+').unwrap_or(argument).trim();

    let optional_argument = || {
        if argument.is_empty() {
            None
        } else {
            Some(argument.to_owned())
        }
    };

    let command = match name {
        "q" | "quit" => MetaCommand::Quit,
        "l" | "list" => MetaCommand::ListDatabases,
        "dt" => MetaCommand::ListTables(optional_argument()),
        "d" => MetaCommand::Describe(optional_argument()),
        "dn" => MetaCommand::ListSchemas(optional_argument()),
        "du" => MetaCommand::ListRoles(optional_argument()),
        "df" => MetaCommand::ListFunctions(optional_argument()),
        "c" | "connect" => MetaCommand::Connect(optional_argument()),
        "x" => MetaCommand::ToggleExpanded,
        "timing" => MetaCommand::ToggleTiming,
        "echo" => MetaCommand::Echo(argument.to_owned()),
        "i" | "include" => MetaCommand::Include(argument.to_owned()),
        "set" => {
            let mut parts = argument.splitn(2, char::is_whitespace);
            let name = parts.next().filter(|part| !part.is_empty());
            let value = parts.next().map(|part| part.trim().to_owned());
            MetaCommand::Set(name.map(str::to_owned), value)
        }
        "?" => MetaCommand::Help,
        "conninfo" => MetaCommand::ConnectionInfo,
        _ => MetaCommand::Unknown(format!("\\{name}")),
    };
    Some(command)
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
    fn list_commands_with_and_without_patterns() {
        assert_eq!(
            parse_meta_command("\\dt"),
            Some(MetaCommand::ListTables(None))
        );
        assert_eq!(
            parse_meta_command("\\dt foo"),
            Some(MetaCommand::ListTables(Some("foo".to_owned())))
        );
        assert_eq!(
            parse_meta_command("\\dn"),
            Some(MetaCommand::ListSchemas(None))
        );
        assert_eq!(
            parse_meta_command("\\du"),
            Some(MetaCommand::ListRoles(None))
        );
        assert_eq!(
            parse_meta_command("\\df"),
            Some(MetaCommand::ListFunctions(None))
        );
    }

    #[test]
    fn plus_suffix_is_ignored() {
        assert_eq!(
            parse_meta_command("\\dt+ foo"),
            Some(MetaCommand::ListTables(Some("foo".to_owned())))
        );
        assert_eq!(
            parse_meta_command("\\d+"),
            Some(MetaCommand::Describe(None))
        );
    }

    #[test]
    fn describe_with_quoted_name() {
        assert_eq!(
            parse_meta_command("\\d \"My Table\""),
            Some(MetaCommand::Describe(Some("\"My Table\"".to_owned())))
        );
    }

    #[test]
    fn connect_with_database() {
        assert_eq!(
            parse_meta_command("\\c app"),
            Some(MetaCommand::Connect(Some("app".to_owned())))
        );
        assert_eq!(parse_meta_command("\\c"), Some(MetaCommand::Connect(None)));
    }

    #[test]
    fn echo_keeps_the_rest_of_the_line() {
        assert_eq!(
            parse_meta_command("\\echo hello   world"),
            Some(MetaCommand::Echo("hello   world".to_owned()))
        );
    }

    #[test]
    fn include_keeps_the_path() {
        assert_eq!(
            parse_meta_command("\\i some/file.sql"),
            Some(MetaCommand::Include("some/file.sql".to_owned()))
        );
    }

    #[test]
    fn set_forms() {
        assert_eq!(
            parse_meta_command("\\set foo bar baz"),
            Some(MetaCommand::Set(
                Some("foo".to_owned()),
                Some("bar baz".to_owned())
            ))
        );
        assert_eq!(
            parse_meta_command("\\set foo"),
            Some(MetaCommand::Set(Some("foo".to_owned()), None))
        );
        assert_eq!(
            parse_meta_command("\\set"),
            Some(MetaCommand::Set(None, None))
        );
    }

    #[test]
    fn help_and_conninfo() {
        assert_eq!(parse_meta_command("\\?"), Some(MetaCommand::Help));
        assert_eq!(
            parse_meta_command("\\conninfo"),
            Some(MetaCommand::ConnectionInfo)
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
