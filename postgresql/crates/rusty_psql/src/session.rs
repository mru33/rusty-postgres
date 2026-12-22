//! The terminal session: connection handling, the read-eval-print loop and
//! meta-command execution.
//!
//! The REPL accumulates lines with [`crate::split::StatementSplitter`], sends
//! complete statements through `rusty_client`'s simple query protocol and
//! prints each result with [`crate::format`]. Backslash commands are handled
//! locally, but most of them run ordinary SQL against the server's system
//! catalogs.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

use rusty_client::{Client, ClientError, ClientOptions, QueryResult};

use crate::error::{render_client_error, render_connection_error, render_notice};
use crate::format::{OutputFormat, PrintSettings, render};
use crate::history::append_history;
use crate::meta::{MetaCommand, parse_meta_command, parse_relation_name};
use crate::password::{PasswordAction, SttyEcho, next_password_action, prompt_password};
use crate::prompt::{continuation_prompt, primary_prompt};
use crate::split::StatementSplitter;
use crate::variables::substitute;

/// Maximum nesting depth for `\i`.
const MAX_INCLUDE_DEPTH: usize = 20;

const LIST_DATABASES: &str = "\
SELECT datname AS \"Name\", datcollate AS \"Collate\", datctype AS \"Ctype\" \
FROM pg_catalog.pg_database ORDER BY 1;";

const LIST_TABLES: &str = "\
SELECT n.nspname AS \"Schema\", c.relname AS \"Name\" \
FROM pg_catalog.pg_class c \
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
WHERE c.relkind IN ('r', 'p') \
AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
ORDER BY 1, 2;";

const LIST_RELATIONS: &str = "\
SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
CASE c.relkind \
WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' \
WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' \
WHEN 'S' THEN 'sequence' WHEN 'f' THEN 'foreign table' \
WHEN 'i' THEN 'index' ELSE 'other' END AS \"Type\" \
FROM pg_catalog.pg_class c \
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f') \
AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
ORDER BY 1, 2;";

const LIST_SCHEMAS: &str = "\
SELECT nspname AS \"Name\" FROM pg_catalog.pg_namespace ORDER BY 1;";

const LIST_ROLES: &str = "\
SELECT rolname AS \"Role name\", rolsuper AS \"Superuser\", \
rolcanlogin AS \"Login\" FROM pg_catalog.pg_authid ORDER BY 1;";

const LIST_FUNCTIONS: &str = "\
SELECT n.nspname AS \"Schema\", p.proname AS \"Name\" \
FROM pg_catalog.pg_proc p \
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
ORDER BY 1, 2;";

const META_HELP: &str = r"General
  \q                     quit psql
  \?                     show this help
  \conninfo              display information about the current connection
  \echo [STRING]         write string to standard output
  \i FILE                execute commands from file
  \set [NAME [VALUE]]    set or unset a variable; list variables without arguments

Connection
  \c [DBNAME]            connect to a database

Informational
  \d [NAME]              describe table, view, sequence or index
  \dt [PATTERN]          list tables
  \dn [PATTERN]          list schemas
  \du [PATTERN]          list roles
  \df [PATTERN]          list functions
  \l                     list databases

Formatting
  \x                     toggle expanded output
  \timing                toggle timing of commands
";

/// Extra state for a [`Session`] besides the connection.
#[derive(Clone, Debug, Default)]
pub struct SessionConfig {
    /// Display options.
    pub settings: PrintSettings,
    /// psql variables available for `:name` substitution.
    pub variables: BTreeMap<String, String>,
    /// Where interactive input is appended; `None` disables history.
    pub history_path: Option<PathBuf>,
}

/// What happened while executing one statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecOutcome {
    Ok,
    Error,
    ConnectionLost,
}

/// What a meta-command wants the caller to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetaOutcome {
    Continue,
    Quit,
    Error,
}

/// An open psql session.
#[derive(Debug)]
pub struct Session {
    client: Client,
    options: ClientOptions,
    database: String,
    superuser: bool,
    settings: PrintSettings,
    variables: BTreeMap<String, String>,
    history_path: Option<PathBuf>,
    timing: bool,
    include_depth: usize,
    lost: bool,
    format_before_expanded: Option<OutputFormat>,
}

/// Connects, prompting for a password when `force_prompt` is set or when the
/// server asks for one.
///
/// Returns the connected client and the options actually used (which may now
/// carry a prompted password).
///
/// # Errors
///
/// Returns the client's connection or authentication error. A password is
/// requested at most once.
pub fn connect_client(
    mut options: ClientOptions,
    force_prompt: bool,
) -> Result<(Client, ClientOptions), ClientError> {
    let mut prompted = false;
    if force_prompt && options.password.is_none() {
        options.password = Some(read_password().map_err(password_error)?);
        prompted = true;
    }
    loop {
        match Client::connect(options.clone()) {
            Ok(client) => return Ok((client, options)),
            Err(error) => {
                let auth_failed = matches!(error, ClientError::Auth(_));
                match next_password_action(prompted, auth_failed) {
                    PasswordAction::Prompt => {
                        options.password = Some(read_password().map_err(password_error)?);
                        prompted = true;
                    }
                    PasswordAction::Connect | PasswordAction::Fail => return Err(error),
                }
            }
        }
    }
}

fn password_error(error: io::Error) -> ClientError {
    ClientError::Auth(format!("could not read password: {error}"))
}

fn read_password() -> io::Result<String> {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stderr = io::stderr();
    let mut writer = stderr.lock();
    let mut echo = SttyEcho;
    prompt_password(&mut reader, &mut writer, Some(&mut echo))
}

impl Session {
    /// Wraps an established connection.
    #[must_use]
    pub fn new(client: Client, options: ClientOptions, config: SessionConfig) -> Self {
        let database = options
            .database
            .clone()
            .unwrap_or_else(|| options.user.clone());
        let superuser = is_superuser(&client);
        Self {
            client,
            options,
            database,
            superuser,
            settings: config.settings,
            variables: config.variables,
            history_path: config.history_path,
            timing: false,
            include_depth: 0,
            lost: false,
            format_before_expanded: None,
        }
    }

    /// The database this session is connected to.
    #[must_use]
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Whether the connected role is a superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.superuser
    }

    /// A one-line description of the connection.
    #[must_use]
    pub fn connection_info(&self) -> String {
        format!(
            "You are connected to database \"{}\" as user \"{}\" on host \"{}\" at port \"{}\".",
            self.database, self.options.user, self.options.host, self.options.port
        )
    }

    /// Runs the interactive read-eval-print loop until end of input or `\q`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error from reading input or writing output.
    pub fn run_interactive(
        &mut self,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<()> {
        let mut splitter = StatementSplitter::new();
        loop {
            let prompt = if splitter.is_empty() {
                primary_prompt(&self.database, self.superuser)
            } else {
                continuation_prompt(&self.database, self.superuser)
            };
            write!(out, "{prompt}")?;
            out.flush()?;

            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                break;
            }
            if let Some(path) = &self.history_path {
                let _ = append_history(path, &line);
            }

            if splitter.is_empty() && line.trim_start().starts_with('\\') {
                if self.handle_meta(&line, out, err)? == MetaOutcome::Quit {
                    return Ok(());
                }
                if self.lost {
                    return Ok(());
                }
                continue;
            }

            if self.run_statements(splitter.feed(&line), out, err)? {
                return Ok(());
            }
        }
        if let Some(rest) = splitter.finish() {
            let _ = self.execute_sql(&rest, out, err)?;
        }
        Ok(())
    }

    /// Runs a script, processing meta-commands as well as SQL.
    ///
    /// Returns `true` when an error was printed.
    ///
    /// # Errors
    ///
    /// Returns an I/O error from reading the script or writing output.
    pub fn run_script(
        &mut self,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<bool> {
        let mut splitter = StatementSplitter::new();
        let mut had_error = false;
        loop {
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                break;
            }
            if splitter.is_empty() && line.trim_start().starts_with('\\') {
                match self.handle_meta(&line, out, err)? {
                    MetaOutcome::Quit => return Ok(had_error),
                    MetaOutcome::Error => had_error = true,
                    MetaOutcome::Continue => {}
                }
                if self.lost {
                    return Ok(true);
                }
                continue;
            }
            for statement in splitter.feed(&line) {
                match self.execute_sql(&statement, out, err)? {
                    ExecOutcome::Error => had_error = true,
                    ExecOutcome::ConnectionLost => return Ok(true),
                    ExecOutcome::Ok => {}
                }
            }
        }
        if let Some(rest) = splitter.finish() {
            match self.execute_sql(&rest, out, err)? {
                ExecOutcome::Error => had_error = true,
                ExecOutcome::ConnectionLost => return Ok(true),
                ExecOutcome::Ok => {}
            }
        }
        Ok(had_error)
    }

    /// Runs one `-c` command: SQL or a single backslash command.
    ///
    /// Returns `true` on success.
    ///
    /// # Errors
    ///
    /// Returns an I/O error while writing output.
    pub fn run_command(
        &mut self,
        command: &str,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<bool> {
        let trimmed = command.trim_start();
        if trimmed.starts_with('\\') {
            return Ok(!matches!(
                self.handle_meta(trimmed, out, err)?,
                MetaOutcome::Error
            ));
        }
        Ok(self.execute_sql(command, out, err)? == ExecOutcome::Ok)
    }

    fn run_statements(
        &mut self,
        statements: Vec<String>,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<bool> {
        for statement in statements {
            if self.execute_sql(&statement, out, err)? == ExecOutcome::ConnectionLost {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn execute_sql(
        &mut self,
        sql: &str,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<ExecOutcome> {
        let sql = substitute(sql, &self.variables);
        if sql.trim().is_empty() {
            return Ok(ExecOutcome::Ok);
        }
        let start = Instant::now();
        let result = self.client.simple_query(&sql);
        let elapsed = start.elapsed();
        self.print_pending(err)?;
        match result {
            Ok(results) => {
                for result in &results {
                    self.print_result(result, out)?;
                }
                if self.timing {
                    writeln!(out, "Time: {:.3} ms", elapsed.as_secs_f64() * 1000.0)?;
                }
                Ok(ExecOutcome::Ok)
            }
            Err(error) => {
                writeln!(err, "{}", render_client_error(&error))?;
                if is_connection_loss(&error) {
                    self.lost = true;
                    Ok(ExecOutcome::ConnectionLost)
                } else {
                    Ok(ExecOutcome::Error)
                }
            }
        }
    }

    fn print_result(&self, result: &QueryResult, out: &mut dyn Write) -> io::Result<()> {
        if !result.columns.is_empty() {
            write!(out, "{}", render(result, &self.settings))?;
        } else if let Some(tag) = &result.command_tag {
            if !self.settings.quiet {
                writeln!(out, "{tag}")?;
            }
        }
        Ok(())
    }

    fn print_pending(&mut self, err: &mut dyn Write) -> io::Result<()> {
        for notice in self.client.notices() {
            writeln!(err, "{}", render_notice(&notice))?;
        }
        for notification in self.client.notifications() {
            writeln!(
                err,
                "Asynchronous notification \"{}\" with payload \"{}\" received from server process with PID {}.",
                notification.channel, notification.payload, notification.process_id
            )?;
        }
        Ok(())
    }

    fn handle_meta(
        &mut self,
        line: &str,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<MetaOutcome> {
        let Some(command) = parse_meta_command(line) else {
            return Ok(MetaOutcome::Continue);
        };
        match command {
            MetaCommand::Quit => Ok(MetaOutcome::Quit),
            MetaCommand::ListDatabases => self.query_meta(LIST_DATABASES, None, out, err),
            MetaCommand::ListTables(pattern) => {
                self.query_meta(LIST_TABLES, pattern.as_deref(), out, err)
            }
            MetaCommand::Describe(None) => self.query_meta(LIST_RELATIONS, None, out, err),
            MetaCommand::Describe(Some(name)) => self.describe(&name, out, err),
            MetaCommand::ListSchemas(pattern) => {
                self.query_meta(LIST_SCHEMAS, pattern.as_deref(), out, err)
            }
            MetaCommand::ListRoles(pattern) => {
                self.query_meta(LIST_ROLES, pattern.as_deref(), out, err)
            }
            MetaCommand::ListFunctions(pattern) => {
                self.query_meta(LIST_FUNCTIONS, pattern.as_deref(), out, err)
            }
            MetaCommand::Connect(database) => self.reconnect(database, out, err),
            MetaCommand::ToggleExpanded => {
                if self.settings.format == OutputFormat::Expanded {
                    self.settings.format = self
                        .format_before_expanded
                        .take()
                        .unwrap_or(OutputFormat::Aligned);
                } else {
                    self.format_before_expanded = Some(self.settings.format);
                    self.settings.format = OutputFormat::Expanded;
                }
                if !self.settings.quiet {
                    let state = if self.settings.format == OutputFormat::Expanded {
                        "on"
                    } else {
                        "off"
                    };
                    writeln!(out, "Expanded display is {state}.")?;
                }
                Ok(MetaOutcome::Continue)
            }
            MetaCommand::ToggleTiming => {
                self.timing = !self.timing;
                if !self.settings.quiet {
                    writeln!(out, "Timing is {}.", if self.timing { "on" } else { "off" })?;
                }
                Ok(MetaOutcome::Continue)
            }
            MetaCommand::Echo(text) => {
                writeln!(out, "{}", substitute(&text, &self.variables))?;
                Ok(MetaOutcome::Continue)
            }
            MetaCommand::Include(path) => self.include(&path, out, err),
            MetaCommand::Set(name, value) => {
                match (name, value) {
                    (Some(name), Some(value)) => {
                        self.variables.insert(name, value);
                    }
                    (Some(name), None) => {
                        self.variables.remove(&name);
                    }
                    (None, _) => {
                        for (name, value) in &self.variables {
                            writeln!(out, "{name} = {value}")?;
                        }
                    }
                }
                Ok(MetaOutcome::Continue)
            }
            MetaCommand::Help => {
                write!(out, "{}", META_HELP)?;
                Ok(MetaOutcome::Continue)
            }
            MetaCommand::ConnectionInfo => {
                writeln!(out, "{}", self.connection_info())?;
                Ok(MetaOutcome::Continue)
            }
            MetaCommand::Unknown(name) => {
                writeln!(err, "invalid command {name}. Try \\? for help.")?;
                Ok(MetaOutcome::Error)
            }
        }
    }

    fn query_meta(
        &mut self,
        sql: &str,
        pattern: Option<&str>,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<MetaOutcome> {
        let result = self.client.simple_query(sql);
        self.print_pending(err)?;
        match result {
            Ok(results) => {
                for mut result in results {
                    if let Some(pattern) = pattern {
                        filter_rows(&mut result, pattern);
                    }
                    self.print_result(&result, out)?;
                }
                Ok(MetaOutcome::Continue)
            }
            Err(error) => {
                writeln!(err, "{}", render_client_error(&error))?;
                if is_connection_loss(&error) {
                    self.lost = true;
                }
                Ok(MetaOutcome::Error)
            }
        }
    }

    fn describe(
        &mut self,
        raw: &str,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<MetaOutcome> {
        let (schema, name) = parse_relation_name(raw);
        let schema_filter = schema
            .as_deref()
            .map(|schema| format!(" AND n.nspname = {}", quote_literal(schema)))
            .unwrap_or_default();
        let check = format!(
            "SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname = {}{schema_filter};",
            quote_literal(&name)
        );
        match self.client.simple_query(&check) {
            Ok(results) if results.iter().any(|result| !result.rows.is_empty()) => {
                let sql = format!(
                    "SELECT a.attname AS \"Column\", t.typname AS \"Type\", \
                     CASE WHEN a.attnotnull THEN 'not null' ELSE '' END AS \"Nullable\" \
                     FROM pg_catalog.pg_attribute a \
                     JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
                     WHERE c.relname = {}{schema_filter} \
                     AND a.attnum > 0 AND NOT a.attisdropped \
                     ORDER BY a.attnum;",
                    quote_literal(&name)
                );
                self.query_meta(&sql, None, out, err)
            }
            Ok(_) => {
                writeln!(err, "Did not find any relation named \"{raw}\".")?;
                Ok(MetaOutcome::Error)
            }
            Err(error) => {
                writeln!(err, "{}", render_client_error(&error))?;
                if is_connection_loss(&error) {
                    self.lost = true;
                }
                Ok(MetaOutcome::Error)
            }
        }
    }

    fn reconnect(
        &mut self,
        database: Option<String>,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<MetaOutcome> {
        let database = database
            .map(|name| unquote_path(&name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.database.clone());
        let mut options = self.options.clone();
        options.database = Some(database.clone());
        match connect_client(options, false) {
            Ok((client, options)) => {
                let old = std::mem::replace(&mut self.client, client);
                let _ = old.close();
                self.options = options;
                self.database = database;
                self.superuser = is_superuser(&self.client);
                if !self.settings.quiet {
                    writeln!(
                        out,
                        "You are now connected to database \"{}\" as user \"{}\".",
                        self.database, self.options.user
                    )?;
                }
                Ok(MetaOutcome::Continue)
            }
            Err(error) => {
                writeln!(
                    err,
                    "{}",
                    render_connection_error(&self.options.host, self.options.port, &error)
                )?;
                Ok(MetaOutcome::Error)
            }
        }
    }

    fn include(
        &mut self,
        raw: &str,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<MetaOutcome> {
        let path = unquote_path(raw);
        if path.is_empty() {
            writeln!(err, "\\i: missing required argument")?;
            return Ok(MetaOutcome::Error);
        }
        if self.include_depth >= MAX_INCLUDE_DEPTH {
            writeln!(err, "\\i: maximum include depth exceeded")?;
            return Ok(MetaOutcome::Error);
        }
        match fs::read_to_string(&path) {
            Ok(contents) => {
                self.include_depth += 1;
                let mut cursor = io::Cursor::new(contents);
                let result = self.run_script(&mut cursor, out, err);
                self.include_depth -= 1;
                match result {
                    Ok(true) => Ok(MetaOutcome::Error),
                    Ok(false) => Ok(MetaOutcome::Continue),
                    Err(error) => {
                        writeln!(err, "psql: error: {error}")?;
                        Ok(MetaOutcome::Error)
                    }
                }
            }
            Err(error) => {
                writeln!(err, "psql: error: could not read file \"{path}\": {error}")?;
                Ok(MetaOutcome::Error)
            }
        }
    }
}

fn is_superuser(client: &Client) -> bool {
    matches!(
        client.parameter("is_superuser"),
        Some("on" | "true" | "1" | "yes")
    )
}

fn is_connection_loss(error: &ClientError) -> bool {
    matches!(error, ClientError::Io(_) | ClientError::Timeout)
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn filter_rows(result: &mut QueryResult, pattern: &str) {
    let needle = pattern.to_lowercase();
    result.rows.retain(|row| {
        row.iter().any(|cell| {
            cell.as_ref().is_some_and(|bytes| {
                String::from_utf8_lossy(bytes)
                    .to_lowercase()
                    .contains(&needle)
            })
        })
    });
}

fn unquote_path(raw: &str) -> String {
    let raw = raw.trim();
    let mut chars = raw.chars();
    if let (Some(first), Some(last)) = (chars.next(), raw.chars().last()) {
        if raw.len() >= 2 && first == last && (first == '\'' || first == '"') {
            let inner = &raw[first.len_utf8()..raw.len() - last.len_utf8()];
            let doubled = format!("{first}{first}");
            return inner.replace(&doubled, &first.to_string());
        }
    }
    raw.to_owned()
}

#[cfg(test)]
mod tests {
    use rusty_client::Column;

    use super::*;

    #[test]
    fn quotes_literals() {
        assert_eq!(quote_literal("plain"), "'plain'");
        assert_eq!(quote_literal("it's"), "'it''s'");
    }

    #[test]
    fn unquotes_paths() {
        assert_eq!(unquote_path("plain.sql"), "plain.sql");
        assert_eq!(unquote_path("'with space.sql'"), "with space.sql");
        assert_eq!(unquote_path("\"a\"\"b\""), "a\"b");
        assert_eq!(unquote_path("'unterminated"), "'unterminated");
    }

    #[test]
    fn filters_rows_case_insensitively() {
        let mut result = QueryResult {
            command_tag: Some("SELECT 2".to_owned()),
            columns: vec![Column {
                name: "Name".to_owned(),
                type_oid: 25,
                format: 0,
            }],
            rows: vec![
                vec![Some(b"alpha".to_vec())],
                vec![Some(b"beta".to_vec())],
                vec![None],
            ],
        };
        filter_rows(&mut result, "ALP");
        assert_eq!(result.rows, vec![vec![Some(b"alpha".to_vec())]]);
    }

    #[test]
    fn connection_loss_is_detected() {
        assert!(is_connection_loss(&ClientError::Io(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "gone"
        ))));
        assert!(is_connection_loss(&ClientError::Timeout));
        assert!(!is_connection_loss(&ClientError::Unsupported(
            "x".to_owned()
        )));
    }
}
