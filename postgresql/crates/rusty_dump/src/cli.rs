//! Command-line parsing for `pg_dump` and `pg_restore`.
//!
//! Parsing is pure: it takes the arguments after the program name and never
//! reads the environment. Connection defaults are filled in separately by
//! [`ConnectionOptions::resolve`], which takes an environment lookup so it can
//! be tested without touching the process environment.

use std::fmt;
use std::path::PathBuf;

use crate::archive::Section;

/// Connection settings shared by both commands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectionOptions {
    /// `-h`/`--host`.
    pub host: Option<String>,
    /// `-p`/`--port`.
    pub port: Option<u16>,
    /// `-U`/`--username`.
    pub user: Option<String>,
    /// `-d`/`--dbname`.
    pub database: Option<String>,
    /// `--role`, applied with `SET ROLE` after connecting.
    pub role: Option<String>,
}

/// Connection settings after applying environment defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionParams {
    /// Server host or Unix socket path.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Role name.
    pub user: String,
    /// Database name.
    pub database: String,
    /// Password from `PGPASSWORD`, if any.
    pub password: Option<String>,
    /// Role to assume after connecting.
    pub role: Option<String>,
}

impl ConnectionParams {
    /// The `SET ROLE` statement for this connection, if a role was requested.
    pub fn role_sql(&self) -> Option<String> {
        self.role
            .as_deref()
            .map(|role| format!("SET ROLE {}", crate::quote::quote_ident(role)))
    }
}

impl ConnectionOptions {
    /// Fills unset options from `env`, using libpq-style variable names.
    #[must_use]
    pub fn resolve<F>(&self, env: F) -> ConnectionParams
    where
        F: Fn(&str) -> Option<String>,
    {
        let user = self
            .user
            .clone()
            .or_else(|| env("PGUSER"))
            .or_else(|| env("USER"))
            .or_else(|| env("USERNAME"))
            .unwrap_or_else(|| "postgres".to_owned());
        let database = self
            .database
            .clone()
            .or_else(|| env("PGDATABASE"))
            .unwrap_or_else(|| user.clone());
        ConnectionParams {
            host: self
                .host
                .clone()
                .or_else(|| env("PGHOST"))
                .unwrap_or_else(|| "127.0.0.1".to_owned()),
            port: self
                .port
                .or_else(|| env("PGPORT").and_then(|value| value.parse().ok()))
                .unwrap_or(5432),
            user,
            database,
            password: env("PGPASSWORD"),
            role: self.role.clone(),
        }
    }
}

/// The `SET lock_timeout` statement for `--lock-wait-timeout`.
pub fn lock_timeout_sql(timeout: &str) -> String {
    format!(
        "SET lock_timeout = {}",
        crate::quote::quote_literal(timeout)
    )
}

/// A command-line syntax error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliError {
    /// An option name was not recognised.
    UnknownOption(String),
    /// An option that needs a value was the last argument.
    MissingValue(String),
    /// A value could not be parsed.
    InvalidValue {
        /// The option name.
        option: String,
        /// The offending value.
        value: String,
        /// What was expected.
        expected: &'static str,
    },
    /// A non-option argument was given where none is allowed.
    UnexpectedArgument(String),
    /// Options that cannot be combined were given together.
    Conflict(&'static str),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOption(option) => write!(f, "unrecognized option '{option}'"),
            Self::MissingValue(option) => write!(f, "option '{option}' requires an argument"),
            Self::InvalidValue {
                option,
                value,
                expected,
            } => write!(
                f,
                "invalid value '{value}' for option '{option}': expected {expected}"
            ),
            Self::UnexpectedArgument(argument) => write!(f, "unexpected argument '{argument}'"),
            Self::Conflict(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for CliError {}

/// Output format for `pg_dump`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// Plain SQL text.
    #[default]
    Plain,
    /// The Rusty custom archive.
    Custom,
    /// A tar archive with `toc.dat` and numbered data files.
    Tar,
    /// A directory with `toc.dat` and numbered data files.
    Directory,
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain => f.write_str("plain"),
            Self::Custom => f.write_str("custom"),
            Self::Tar => f.write_str("tar"),
            Self::Directory => f.write_str("directory"),
        }
    }
}

/// Output style for `--diff`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffMode {
    /// Emit changed and new object SQL with a summary.
    #[default]
    Objects,
    /// Emit a line-oriented diff of each object.
    Sql,
}

/// Parsed `pg_dump` command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DumpOptions {
    /// Connection settings.
    pub connection: ConnectionOptions,
    /// Output format.
    pub format: Format,
    /// `-f`/`--file`; `None` writes to standard output.
    pub file: Option<PathBuf>,
    /// `-s`/`--schema-only`.
    pub schema_only: bool,
    /// `-a`/`--data-only`.
    pub data_only: bool,
    /// `-t`/`--table`, repeatable.
    pub tables: Vec<String>,
    /// `-n`/`--schema`, repeatable.
    pub schemas: Vec<String>,
    /// `-T`/`--exclude-table`, repeatable.
    pub exclude_tables: Vec<String>,
    /// `--exclude-table-data`, repeatable.
    pub exclude_table_data: Vec<String>,
    /// `-N`/`--exclude-schema`, repeatable.
    pub exclude_schemas: Vec<String>,
    /// `--strict-names`.
    pub strict_names: bool,
    /// `--diff` against a previous plain dump.
    pub diff: Option<PathBuf>,
    /// `--diff-mode`.
    pub diff_mode: DiffMode,
    /// `--inserts`.
    pub inserts: bool,
    /// `--column-inserts`.
    pub column_inserts: bool,
    /// `--on-conflict-do-nothing`.
    pub on_conflict_do_nothing: bool,
    /// `--rows-per-insert`, which also implies `--inserts`.
    pub rows_per_insert: Option<usize>,
    /// `-O`/`--no-owner`.
    pub no_owner: bool,
    /// `-x`/`--no-acl`.
    pub no_acl: bool,
    /// `-c`/`--clean`.
    pub clean: bool,
    /// `--if-exists`.
    pub if_exists: bool,
    /// `-C`/`--create`.
    pub create: bool,
    /// `-E`/`--encoding`.
    pub encoding: Option<String>,
    /// `-j`/`--jobs`, the number of parallel data workers.
    pub jobs: usize,
    /// `-Z`/`--compress`, the compression level.
    pub compress: u8,
    /// `--no-tablespaces`.
    pub no_tablespaces: bool,
    /// `--no-table-access-method`.
    pub no_table_access_method: bool,
    /// `--no-security-labels`.
    pub no_security_labels: bool,
    /// `--serializable-deferrable`.
    pub serializable_deferrable: bool,
    /// `--filter`, repeatable filter files.
    pub filters: Vec<PathBuf>,
    /// `--snapshot` exported snapshot identifier.
    pub snapshot: Option<String>,
    /// `--lock-wait-timeout`.
    pub lock_wait_timeout: Option<String>,
    /// `--quote-all-identifiers`.
    pub quote_all_identifiers: bool,
    /// `--no-sync`.
    pub no_sync: bool,
    /// `-v`/`--verbose`.
    pub verbose: bool,
    /// `--help`.
    pub help: bool,
    /// `--version`.
    pub version: bool,
}

impl DumpOptions {
    /// Parses arguments that follow the program name.
    ///
    /// # Errors
    ///
    /// Returns a [`CliError`] for unknown options, missing values, bad ports or
    /// formats, unexpected positional arguments, and conflicting option
    /// combinations.
    pub fn parse_from<I, S>(arguments: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let arguments: Vec<String> = arguments.into_iter().map(Into::into).collect();
        let mut options = Self::default();
        let mut index = 0;
        let mut positional = false;
        while index < arguments.len() {
            let argument = &arguments[index];
            index += 1;
            if argument == "--" && !positional {
                positional = true;
                continue;
            }
            if !positional {
                if let Some(long) = argument.strip_prefix("--") {
                    if long.is_empty() {
                        positional = true;
                        continue;
                    }
                    let (name, inline) = split_long(long);
                    options.apply_long(name, inline, &arguments, &mut index)?;
                    continue;
                }
                if argument.len() > 1 && argument.starts_with('-') {
                    options.apply_short(argument, &arguments, &mut index)?;
                    continue;
                }
            }
            if options.connection.database.is_some() {
                return Err(CliError::UnexpectedArgument(argument.clone()));
            }
            options.connection.database = Some(argument.clone());
        }
        options.validate()?;
        Ok(options)
    }

    fn validate(&self) -> Result<(), CliError> {
        if self.schema_only && self.data_only {
            return Err(CliError::Conflict(
                "options -s/--schema-only and -a/--data-only cannot be used together",
            ));
        }
        if self.if_exists && !self.clean {
            return Err(CliError::Conflict(
                "option --if-exists requires option -c/--clean",
            ));
        }
        if self.on_conflict_do_nothing && !(self.inserts || self.column_inserts) {
            return Err(CliError::Conflict(
                "option --on-conflict-do-nothing requires --inserts or --column-inserts",
            ));
        }
        if self.format == Format::Directory && self.file.is_none() {
            return Err(CliError::Conflict(
                "option -Fd/--format=directory requires -f/--file",
            ));
        }
        if self.jobs > 1 && self.format != Format::Directory {
            return Err(CliError::Conflict(
                "option -j/--jobs requires -Fd/--format=directory",
            ));
        }
        if self.diff.is_some() && self.format != Format::Plain {
            return Err(CliError::Conflict("option --diff requires plain format"));
        }
        if self.diff.is_some() && self.data_only {
            return Err(CliError::Conflict(
                "option --diff cannot be combined with --data-only",
            ));
        }
        if self.diff_mode == DiffMode::Sql && self.diff.is_none() {
            return Err(CliError::Conflict("option --diff-mode requires --diff"));
        }
        if self.snapshot.is_some() && self.serializable_deferrable {
            return Err(CliError::Conflict(
                "options --snapshot and --serializable-deferrable cannot be used together",
            ));
        }
        if self.lock_wait_timeout.as_deref().is_some_and(str::is_empty) {
            return Err(CliError::InvalidValue {
                option: "--lock-wait-timeout".to_owned(),
                value: String::new(),
                expected: "a time value such as 10s or 0",
            });
        }
        Ok(())
    }

    fn apply_long(
        &mut self,
        name: &str,
        inline: Option<String>,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CliError> {
        let option = format!("--{name}");
        match name {
            "host" => self.connection.host = Some(take_value(inline, arguments, index, &option)?),
            "port" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.connection.port = Some(parse_port(&option, &value)?);
            }
            "username" => {
                self.connection.user = Some(take_value(inline, arguments, index, &option)?)
            }
            "dbname" => {
                self.connection.database = Some(take_value(inline, arguments, index, &option)?)
            }
            "format" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.format = parse_format(&option, &value)?;
            }
            "file" => {
                self.file = Some(PathBuf::from(take_value(
                    inline, arguments, index, &option,
                )?))
            }
            "table" => self
                .tables
                .push(take_value(inline, arguments, index, &option)?),
            "schema" => self
                .schemas
                .push(take_value(inline, arguments, index, &option)?),
            "exclude-table" => self
                .exclude_tables
                .push(take_value(inline, arguments, index, &option)?),
            "exclude-table-data" => self
                .exclude_table_data
                .push(take_value(inline, arguments, index, &option)?),
            "exclude-schema" => self
                .exclude_schemas
                .push(take_value(inline, arguments, index, &option)?),
            "role" => self.connection.role = Some(take_value(inline, arguments, index, &option)?),
            "no-tablespaces" => {
                reject_inline(inline, &option)?;
                self.no_tablespaces = true;
            }
            "no-table-access-method" => {
                reject_inline(inline, &option)?;
                self.no_table_access_method = true;
            }
            "no-security-labels" => {
                reject_inline(inline, &option)?;
                self.no_security_labels = true;
            }
            "serializable-deferrable" => {
                reject_inline(inline, &option)?;
                self.serializable_deferrable = true;
            }
            "filter" => self.filters.push(PathBuf::from(take_value(
                inline, arguments, index, &option,
            )?)),
            "snapshot" => self.snapshot = Some(take_value(inline, arguments, index, &option)?),
            "lock-wait-timeout" => {
                self.lock_wait_timeout = Some(take_value(inline, arguments, index, &option)?)
            }
            "quote-all-identifiers" => {
                reject_inline(inline, &option)?;
                self.quote_all_identifiers = true;
            }
            "no-sync" => {
                reject_inline(inline, &option)?;
                self.no_sync = true;
            }
            "strict-names" => {
                reject_inline(inline, &option)?;
                self.strict_names = true;
            }
            "diff" => {
                self.diff = Some(PathBuf::from(take_value(
                    inline, arguments, index, &option,
                )?))
            }
            "diff-mode" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.diff_mode = parse_diff_mode(&option, &value)?;
            }
            "encoding" => self.encoding = Some(take_value(inline, arguments, index, &option)?),
            "jobs" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.jobs = parse_jobs(&option, &value)?;
            }
            "compress" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.compress = parse_compress(&option, &value)?;
            }
            "schema-only" => {
                reject_inline(inline, &option)?;
                self.schema_only = true;
            }
            "data-only" => {
                reject_inline(inline, &option)?;
                self.data_only = true;
            }
            "inserts" => {
                reject_inline(inline, &option)?;
                self.inserts = true;
            }
            "column-inserts" => {
                reject_inline(inline, &option)?;
                self.column_inserts = true;
            }
            "on-conflict-do-nothing" => {
                reject_inline(inline, &option)?;
                self.on_conflict_do_nothing = true;
            }
            "rows-per-insert" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.rows_per_insert = Some(parse_rows_per_insert(&option, &value)?);
                self.inserts = true;
            }
            "no-owner" => {
                reject_inline(inline, &option)?;
                self.no_owner = true;
            }
            "no-acl" => {
                reject_inline(inline, &option)?;
                self.no_acl = true;
            }
            "clean" => {
                reject_inline(inline, &option)?;
                self.clean = true;
            }
            "if-exists" => {
                reject_inline(inline, &option)?;
                self.if_exists = true;
            }
            "create" => {
                reject_inline(inline, &option)?;
                self.create = true;
            }
            "verbose" => {
                reject_inline(inline, &option)?;
                self.verbose = true;
            }
            "help" => {
                reject_inline(inline, &option)?;
                self.help = true;
            }
            "version" => {
                reject_inline(inline, &option)?;
                self.version = true;
            }
            other => return Err(CliError::UnknownOption(format!("--{other}"))),
        }
        Ok(())
    }

    fn apply_short(
        &mut self,
        argument: &str,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CliError> {
        let chars: Vec<char> = argument[1..].chars().collect();
        let mut position = 0;
        while position < chars.len() {
            let flag = chars[position];
            position += 1;
            let option = format!("-{flag}");
            match flag {
                's' => self.schema_only = true,
                'a' => self.data_only = true,
                'O' => self.no_owner = true,
                'x' => self.no_acl = true,
                'c' => self.clean = true,
                'C' => self.create = true,
                'v' => self.verbose = true,
                'h' | 'p' | 'U' | 'd' | 'F' | 'f' | 't' | 'n' | 'T' | 'N' | 'E' | 'j' | 'Z' => {
                    let attached: String = chars[position..].iter().collect();
                    let value = if attached.is_empty() {
                        take_next(arguments, index, &option)?
                    } else {
                        position = chars.len();
                        attached
                    };
                    match flag {
                        'h' => self.connection.host = Some(value),
                        'p' => self.connection.port = Some(parse_port(&option, &value)?),
                        'U' => self.connection.user = Some(value),
                        'd' => self.connection.database = Some(value),
                        'F' => self.format = parse_format(&option, &value)?,
                        'f' => self.file = Some(PathBuf::from(value)),
                        't' => self.tables.push(value),
                        'n' => self.schemas.push(value),
                        'T' => self.exclude_tables.push(value),
                        'N' => self.exclude_schemas.push(value),
                        'E' => self.encoding = Some(value),
                        'j' => self.jobs = parse_jobs(&option, &value)?,
                        'Z' => self.compress = parse_compress(&option, &value)?,
                        _ => unreachable!(),
                    }
                }
                other => return Err(CliError::UnknownOption(format!("-{other}"))),
            }
        }
        Ok(())
    }
}

/// Parsed `pg_restore` command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreOptions {
    /// Connection settings; `-d` selects restore through a client.
    pub connection: ConnectionOptions,
    /// Positional archive path; `None` or `-` reads standard input.
    pub input: Option<PathBuf>,
    /// `-f`/`--file` output for emitted SQL.
    pub file: Option<PathBuf>,
    /// `-l`/`--list`.
    pub list: bool,
    /// `-t`/`--table`, repeatable.
    pub tables: Vec<String>,
    /// `-n`/`--schema`, repeatable.
    pub schemas: Vec<String>,
    /// `-T`/`--exclude-table`, repeatable.
    pub exclude_tables: Vec<String>,
    /// `--exclude-table-data`, repeatable.
    pub exclude_table_data: Vec<String>,
    /// `-N`/`--exclude-schema`, repeatable.
    pub exclude_schemas: Vec<String>,
    /// `-L`/`--use-list`.
    pub use_list: Option<PathBuf>,
    /// `--strict-names`.
    pub strict_names: bool,
    /// `--section`, repeatable.
    pub sections: Vec<Section>,
    /// `-s`/`--schema-only`.
    pub schema_only: bool,
    /// `-a`/`--data-only`.
    pub data_only: bool,
    /// `-c`/`--clean`.
    pub clean: bool,
    /// `--if-exists`.
    pub if_exists: bool,
    /// `-O`/`--no-owner`.
    pub no_owner: bool,
    /// `-x`/`--no-acl`.
    pub no_acl: bool,
    /// `--no-comments`.
    pub no_comments: bool,
    /// `--no-publications`.
    pub no_publications: bool,
    /// `--no-subscriptions`.
    pub no_subscriptions: bool,
    /// `--no-tablespaces`.
    pub no_tablespaces: bool,
    /// `--no-table-access-method`.
    pub no_table_access_method: bool,
    /// `--no-security-labels`.
    pub no_security_labels: bool,
    /// `--serializable-deferrable`.
    pub serializable_deferrable: bool,
    /// `--filter`, repeatable filter files.
    pub filters: Vec<PathBuf>,
    /// `--lock-wait-timeout`.
    pub lock_wait_timeout: Option<String>,
    /// `--no-data-for-failed-tables`.
    pub no_data_for_failed_tables: bool,
    /// `--exit-on-error`.
    pub exit_on_error: bool,
    /// `-C`/`--create`.
    pub create: bool,
    /// `-j`/`--jobs`, the number of parallel restore workers.
    pub jobs: usize,
    /// `-1`/`--single-transaction`.
    pub single_transaction: bool,
    /// `--help`.
    pub help: bool,
    /// `--version`.
    pub version: bool,
}

impl RestoreOptions {
    /// Parses arguments that follow the program name.
    ///
    /// # Errors
    ///
    /// Returns a [`CliError`] for unknown options, missing values, bad ports,
    /// unexpected positional arguments, and conflicting option combinations.
    pub fn parse_from<I, S>(arguments: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let arguments: Vec<String> = arguments.into_iter().map(Into::into).collect();
        let mut options = Self::default();
        let mut index = 0;
        let mut positional = false;
        while index < arguments.len() {
            let argument = &arguments[index];
            index += 1;
            if argument == "--" && !positional {
                positional = true;
                continue;
            }
            if !positional {
                if let Some(long) = argument.strip_prefix("--") {
                    if long.is_empty() {
                        positional = true;
                        continue;
                    }
                    let (name, inline) = split_long(long);
                    options.apply_long(name, inline, &arguments, &mut index)?;
                    continue;
                }
                if argument.len() > 1 && argument.starts_with('-') && argument != "-" {
                    options.apply_short(argument, &arguments, &mut index)?;
                    continue;
                }
            }
            if options.input.is_some() {
                return Err(CliError::UnexpectedArgument(argument.clone()));
            }
            options.input = Some(PathBuf::from(argument));
        }
        options.validate()?;
        Ok(options)
    }

    fn validate(&self) -> Result<(), CliError> {
        if self.schema_only && self.data_only {
            return Err(CliError::Conflict(
                "options -s/--schema-only and -a/--data-only cannot be used together",
            ));
        }
        if self.if_exists && !self.clean {
            return Err(CliError::Conflict(
                "option --if-exists requires option -c/--clean",
            ));
        }
        if self.single_transaction && self.jobs > 1 {
            return Err(CliError::Conflict(
                "options -1/--single-transaction and -j/--jobs cannot be used together",
            ));
        }
        if self.lock_wait_timeout.as_deref().is_some_and(str::is_empty) {
            return Err(CliError::InvalidValue {
                option: "--lock-wait-timeout".to_owned(),
                value: String::new(),
                expected: "a time value such as 10s or 0",
            });
        }
        Ok(())
    }

    fn apply_long(
        &mut self,
        name: &str,
        inline: Option<String>,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CliError> {
        let option = format!("--{name}");
        match name {
            "host" => self.connection.host = Some(take_value(inline, arguments, index, &option)?),
            "port" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.connection.port = Some(parse_port(&option, &value)?);
            }
            "username" => {
                self.connection.user = Some(take_value(inline, arguments, index, &option)?)
            }
            "dbname" => {
                self.connection.database = Some(take_value(inline, arguments, index, &option)?)
            }
            "file" => {
                self.file = Some(PathBuf::from(take_value(
                    inline, arguments, index, &option,
                )?))
            }
            "table" => self
                .tables
                .push(take_value(inline, arguments, index, &option)?),
            "schema" => self
                .schemas
                .push(take_value(inline, arguments, index, &option)?),
            "exclude-table" => self
                .exclude_tables
                .push(take_value(inline, arguments, index, &option)?),
            "exclude-table-data" => self
                .exclude_table_data
                .push(take_value(inline, arguments, index, &option)?),
            "exclude-schema" => self
                .exclude_schemas
                .push(take_value(inline, arguments, index, &option)?),
            "use-list" => {
                self.use_list = Some(PathBuf::from(take_value(
                    inline, arguments, index, &option,
                )?))
            }
            "role" => self.connection.role = Some(take_value(inline, arguments, index, &option)?),
            "no-tablespaces" => {
                reject_inline(inline, &option)?;
                self.no_tablespaces = true;
            }
            "no-table-access-method" => {
                reject_inline(inline, &option)?;
                self.no_table_access_method = true;
            }
            "no-security-labels" => {
                reject_inline(inline, &option)?;
                self.no_security_labels = true;
            }
            "serializable-deferrable" => {
                reject_inline(inline, &option)?;
                self.serializable_deferrable = true;
            }
            "filter" => self.filters.push(PathBuf::from(take_value(
                inline, arguments, index, &option,
            )?)),
            "lock-wait-timeout" => {
                self.lock_wait_timeout = Some(take_value(inline, arguments, index, &option)?)
            }
            "no-data-for-failed-tables" => {
                reject_inline(inline, &option)?;
                self.no_data_for_failed_tables = true;
            }
            "strict-names" => {
                reject_inline(inline, &option)?;
                self.strict_names = true;
            }
            "section" => {
                let value = take_value(inline, arguments, index, &option)?;
                let section = Section::parse(&value).ok_or_else(|| CliError::InvalidValue {
                    option: option.clone(),
                    value,
                    expected: "pre-data, data or post-data",
                })?;
                self.sections.push(section);
            }
            "jobs" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.jobs = parse_jobs(&option, &value)?;
            }
            "single-transaction" => {
                reject_inline(inline, &option)?;
                self.single_transaction = true;
            }
            "list" => {
                reject_inline(inline, &option)?;
                self.list = true;
            }
            "schema-only" => {
                reject_inline(inline, &option)?;
                self.schema_only = true;
            }
            "data-only" => {
                reject_inline(inline, &option)?;
                self.data_only = true;
            }
            "clean" => {
                reject_inline(inline, &option)?;
                self.clean = true;
            }
            "if-exists" => {
                reject_inline(inline, &option)?;
                self.if_exists = true;
            }
            "no-owner" => {
                reject_inline(inline, &option)?;
                self.no_owner = true;
            }
            "no-acl" | "no-privileges" => {
                reject_inline(inline, &option)?;
                self.no_acl = true;
            }
            "no-comments" => {
                reject_inline(inline, &option)?;
                self.no_comments = true;
            }
            "no-publications" => {
                reject_inline(inline, &option)?;
                self.no_publications = true;
            }
            "no-subscriptions" => {
                reject_inline(inline, &option)?;
                self.no_subscriptions = true;
            }
            "exit-on-error" => {
                reject_inline(inline, &option)?;
                self.exit_on_error = true;
            }
            "create" => {
                reject_inline(inline, &option)?;
                self.create = true;
            }
            "help" => {
                reject_inline(inline, &option)?;
                self.help = true;
            }
            "version" => {
                reject_inline(inline, &option)?;
                self.version = true;
            }
            other => return Err(CliError::UnknownOption(format!("--{other}"))),
        }
        Ok(())
    }

    fn apply_short(
        &mut self,
        argument: &str,
        arguments: &[String],
        index: &mut usize,
    ) -> Result<(), CliError> {
        let chars: Vec<char> = argument[1..].chars().collect();
        let mut position = 0;
        while position < chars.len() {
            let flag = chars[position];
            position += 1;
            let option = format!("-{flag}");
            match flag {
                'l' => self.list = true,
                '1' => self.single_transaction = true,
                's' => self.schema_only = true,
                'a' => self.data_only = true,
                'c' => self.clean = true,
                'O' => self.no_owner = true,
                'x' => self.no_acl = true,
                'C' => self.create = true,
                'h' | 'p' | 'U' | 'd' | 'f' | 't' | 'n' | 'T' | 'N' | 'L' | 'j' => {
                    let attached: String = chars[position..].iter().collect();
                    let value = if attached.is_empty() {
                        take_next(arguments, index, &option)?
                    } else {
                        position = chars.len();
                        attached
                    };
                    match flag {
                        'h' => self.connection.host = Some(value),
                        'p' => self.connection.port = Some(parse_port(&option, &value)?),
                        'U' => self.connection.user = Some(value),
                        'd' => self.connection.database = Some(value),
                        'f' => self.file = Some(PathBuf::from(value)),
                        't' => self.tables.push(value),
                        'n' => self.schemas.push(value),
                        'T' => self.exclude_tables.push(value),
                        'N' => self.exclude_schemas.push(value),
                        'L' => self.use_list = Some(PathBuf::from(value)),
                        'j' => self.jobs = parse_jobs(&option, &value)?,
                        _ => unreachable!(),
                    }
                }
                other => return Err(CliError::UnknownOption(format!("-{other}"))),
            }
        }
        Ok(())
    }
}

fn split_long(long: &str) -> (&str, Option<String>) {
    match long.split_once('=') {
        Some((name, value)) => (name, Some(value.to_owned())),
        None => (long, None),
    }
}

fn take_next(arguments: &[String], index: &mut usize, option: &str) -> Result<String, CliError> {
    let value = arguments
        .get(*index)
        .cloned()
        .ok_or_else(|| CliError::MissingValue(option.to_owned()))?;
    *index += 1;
    Ok(value)
}

fn take_value(
    inline: Option<String>,
    arguments: &[String],
    index: &mut usize,
    option: &str,
) -> Result<String, CliError> {
    match inline {
        Some(value) => Ok(value),
        None => take_next(arguments, index, option),
    }
}

fn reject_inline(inline: Option<String>, option: &str) -> Result<(), CliError> {
    match inline {
        Some(value) => Err(CliError::InvalidValue {
            option: option.to_owned(),
            value,
            expected: "no value",
        }),
        None => Ok(()),
    }
}

fn parse_port(option: &str, value: &str) -> Result<u16, CliError> {
    value.parse().map_err(|_| CliError::InvalidValue {
        option: option.to_owned(),
        value: value.to_owned(),
        expected: "a port number between 0 and 65535",
    })
}

fn parse_format(option: &str, value: &str) -> Result<Format, CliError> {
    match value {
        "plain" | "p" => Ok(Format::Plain),
        "custom" | "c" => Ok(Format::Custom),
        "tar" | "t" => Ok(Format::Tar),
        "directory" | "d" => Ok(Format::Directory),
        other => Err(CliError::InvalidValue {
            option: option.to_owned(),
            value: other.to_owned(),
            expected: "plain, custom, tar or directory",
        }),
    }
}

fn parse_diff_mode(option: &str, value: &str) -> Result<DiffMode, CliError> {
    match value {
        "objects" => Ok(DiffMode::Objects),
        "sql" => Ok(DiffMode::Sql),
        other => Err(CliError::InvalidValue {
            option: option.to_owned(),
            value: other.to_owned(),
            expected: "objects or sql",
        }),
    }
}

fn parse_compress(option: &str, value: &str) -> Result<u8, CliError> {
    let level: u8 = value.parse().map_err(|_| CliError::InvalidValue {
        option: option.to_owned(),
        value: value.to_owned(),
        expected: "a compression level from 0 to 9",
    })?;
    if level > 9 {
        return Err(CliError::InvalidValue {
            option: option.to_owned(),
            value: value.to_owned(),
            expected: "a compression level from 0 to 9",
        });
    }
    Ok(level)
}

fn parse_rows_per_insert(option: &str, value: &str) -> Result<usize, CliError> {
    let rows: usize = value.parse().map_err(|_| CliError::InvalidValue {
        option: option.to_owned(),
        value: value.to_owned(),
        expected: "a positive number of rows",
    })?;
    if rows == 0 {
        return Err(CliError::InvalidValue {
            option: option.to_owned(),
            value: value.to_owned(),
            expected: "a positive number of rows",
        });
    }
    Ok(rows)
}

fn parse_jobs(option: &str, value: &str) -> Result<usize, CliError> {
    let jobs: usize = value.parse().map_err(|_| CliError::InvalidValue {
        option: option.to_owned(),
        value: value.to_owned(),
        expected: "a positive number of jobs",
    })?;
    if jobs == 0 {
        return Err(CliError::InvalidValue {
            option: option.to_owned(),
            value: value.to_owned(),
            expected: "a positive number of jobs",
        });
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dump(arguments: &[&str]) -> Result<DumpOptions, CliError> {
        DumpOptions::parse_from(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    fn restore(arguments: &[&str]) -> Result<RestoreOptions, CliError> {
        RestoreOptions::parse_from(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn dump_defaults() {
        let options = dump(&[]).unwrap();
        assert_eq!(options, DumpOptions::default());
        assert_eq!(options.format, Format::Plain);
        let params = options.connection.resolve(no_env);
        assert_eq!(params.host, "127.0.0.1");
        assert_eq!(params.port, 5432);
        assert_eq!(params.user, "postgres");
        assert_eq!(params.database, "postgres");
    }

    #[test]
    fn dump_connection_options() {
        let options =
            dump(&["-h", "db.example", "-p", "6543", "-U", "alice", "-d", "app"]).unwrap();
        assert_eq!(options.connection.host.as_deref(), Some("db.example"));
        assert_eq!(options.connection.port, Some(6543));
        assert_eq!(options.connection.user.as_deref(), Some("alice"));
        assert_eq!(options.connection.database.as_deref(), Some("app"));
    }

    #[test]
    fn dump_positional_database() {
        let options = dump(&["app"]).unwrap();
        assert_eq!(options.connection.database.as_deref(), Some("app"));
        assert_eq!(
            dump(&["app", "other"]).unwrap_err(),
            CliError::UnexpectedArgument("other".to_owned())
        );
    }

    #[test]
    fn dump_output_modes() {
        let options = dump(&[
            "--format=custom",
            "--file=out.dump",
            "--schema-only",
            "--clean",
            "--if-exists",
            "--create",
            "--no-owner",
            "--no-acl",
            "--encoding=LATIN1",
        ])
        .unwrap();
        assert_eq!(options.format, Format::Custom);
        assert_eq!(options.file, Some(PathBuf::from("out.dump")));
        assert!(options.schema_only);
        assert!(options.clean);
        assert!(options.if_exists);
        assert!(options.create);
        assert!(options.no_owner);
        assert!(options.no_acl);
        assert_eq!(options.encoding.as_deref(), Some("LATIN1"));
        assert_eq!(dump(&["-Fp"]).unwrap().format, Format::Plain);
        assert_eq!(dump(&["-F", "c"]).unwrap().format, Format::Custom);
    }

    #[test]
    fn dump_tar_and_directory_formats() {
        assert_eq!(dump(&["-Ft"]).unwrap().format, Format::Tar);
        let directory = dump(&["-Fd", "-f", "out", "-j", "4"]).unwrap();
        assert_eq!(directory.format, Format::Directory);
        assert_eq!(directory.jobs, 4);
        assert_eq!(directory.file, Some(PathBuf::from("out")));
        assert!(matches!(dump(&["-Fd"]), Err(CliError::Conflict(_))));
        assert!(matches!(dump(&["-j", "2"]), Err(CliError::Conflict(_))));
        assert!(matches!(
            dump(&["-j", "0"]),
            Err(CliError::InvalidValue { .. })
        ));
    }

    #[test]
    fn restore_jobs() {
        assert_eq!(restore(&["-j", "3"]).unwrap().jobs, 3);
    }

    #[test]
    fn dump_schema_strict_names_and_compression() {
        let options = dump(&["-n", "app", "--schema=public", "--strict-names", "-Z", "9"]).unwrap();
        assert_eq!(options.schemas, ["app", "public"]);
        assert!(options.strict_names);
        assert_eq!(options.compress, 9);
        assert!(matches!(
            dump(&["-Z", "10"]),
            Err(CliError::InvalidValue { .. })
        ));
    }

    #[test]
    fn dump_diff_options() {
        let options = dump(&["--diff", "old.sql", "--diff-mode=sql"]).unwrap();
        assert_eq!(options.diff, Some(PathBuf::from("old.sql")));
        assert_eq!(options.diff_mode, DiffMode::Sql);
        assert!(matches!(
            dump(&["--diff", "old.sql", "-Fc"]),
            Err(CliError::Conflict(_))
        ));
        assert!(matches!(
            dump(&["--diff-mode=sql"]),
            Err(CliError::Conflict(_))
        ));
        assert!(matches!(
            dump(&["--diff", "old.sql", "-a"]),
            Err(CliError::Conflict(_))
        ));
    }

    #[test]
    fn restore_new_filters() {
        let options = restore(&[
            "-n",
            "app",
            "--strict-names",
            "--no-comments",
            "--no-publications",
            "--no-subscriptions",
            "--exit-on-error",
        ])
        .unwrap();
        assert_eq!(options.schemas, ["app"]);
        assert!(options.strict_names);
        assert!(options.no_comments);
        assert!(options.no_publications);
        assert!(options.no_subscriptions);
        assert!(options.exit_on_error);
    }

    #[test]
    fn role_is_resolved_into_set_role_sql() {
        let options = dump(&["--role=alice"]).unwrap();
        assert_eq!(options.connection.role.as_deref(), Some("alice"));
        let params = options.connection.resolve(no_env);
        assert_eq!(params.role_sql().as_deref(), Some("SET ROLE \"alice\""));
        assert_eq!(
            ConnectionOptions::default().resolve(no_env).role_sql(),
            None
        );
    }

    #[test]
    fn dump_excludes_and_compatibility_flags() {
        let options = dump(&[
            "-T",
            "logs",
            "--exclude-table-data=events",
            "-N",
            "archive",
            "--no-tablespaces",
            "--no-table-access-method",
            "--no-security-labels",
            "--serializable-deferrable",
        ])
        .unwrap();
        assert_eq!(options.exclude_tables, ["logs"]);
        assert_eq!(options.exclude_table_data, ["events"]);
        assert_eq!(options.exclude_schemas, ["archive"]);
        assert!(options.no_tablespaces);
        assert!(options.no_table_access_method);
        assert!(options.no_security_labels);
        assert!(options.serializable_deferrable);
    }

    #[test]
    fn restore_excludes_and_use_list() {
        let options = restore(&[
            "-T",
            "logs",
            "--exclude-table-data=events",
            "-N",
            "archive",
            "-L",
            "list.txt",
        ])
        .unwrap();
        assert_eq!(options.exclude_tables, ["logs"]);
        assert_eq!(options.exclude_table_data, ["events"]);
        assert_eq!(options.exclude_schemas, ["archive"]);
        assert_eq!(options.use_list, Some(PathBuf::from("list.txt")));
    }

    #[test]
    fn dump_filter_snapshot_and_lock_options() {
        let options = dump(&[
            "--filter=a.txt",
            "--filter",
            "b.txt",
            "--snapshot=0001-1",
            "--lock-wait-timeout=10s",
            "--quote-all-identifiers",
            "--no-sync",
        ])
        .unwrap();
        assert_eq!(
            options.filters,
            [PathBuf::from("a.txt"), PathBuf::from("b.txt")]
        );
        assert_eq!(options.snapshot.as_deref(), Some("0001-1"));
        assert_eq!(options.lock_wait_timeout.as_deref(), Some("10s"));
        assert!(options.quote_all_identifiers);
        assert!(options.no_sync);
        assert_eq!(lock_timeout_sql("10s"), "SET lock_timeout = '10s'");
        assert!(matches!(
            dump(&["--snapshot=x", "--serializable-deferrable"]),
            Err(CliError::Conflict(_))
        ));
    }

    #[test]
    fn restore_filter_and_failed_table_options() {
        let options = restore(&[
            "--filter=f.txt",
            "--lock-wait-timeout=5s",
            "--no-data-for-failed-tables",
        ])
        .unwrap();
        assert_eq!(options.filters, [PathBuf::from("f.txt")]);
        assert_eq!(options.lock_wait_timeout.as_deref(), Some("5s"));
        assert!(options.no_data_for_failed_tables);
    }

    #[test]
    fn dump_tables_repeat() {
        let options = dump(&["-t", "a", "--table=b", "-t", "public.c"]).unwrap();
        assert_eq!(options.tables, ["a", "b", "public.c"]);
    }

    #[test]
    fn dump_insert_modes() {
        let options = dump(&["--inserts", "--on-conflict-do-nothing", "--data-only"]).unwrap();
        assert!(options.inserts);
        assert!(options.on_conflict_do_nothing);
        assert!(options.data_only);
        let columns = dump(&["--column-inserts"]).unwrap();
        assert!(columns.column_inserts);
        let batched = dump(&["--rows-per-insert=8"]).unwrap();
        assert_eq!(batched.rows_per_insert, Some(8));
        assert!(batched.inserts, "--rows-per-insert implies --inserts");
        assert!(matches!(
            dump(&["--rows-per-insert=0"]),
            Err(CliError::InvalidValue { .. })
        ));
        assert!(matches!(
            dump(&["--rows-per-insert=many"]),
            Err(CliError::InvalidValue { .. })
        ));
    }

    #[test]
    fn dump_conflicts() {
        assert!(matches!(dump(&["-s", "-a"]), Err(CliError::Conflict(_))));
        assert!(matches!(dump(&["--if-exists"]), Err(CliError::Conflict(_))));
        assert!(matches!(
            dump(&["--on-conflict-do-nothing"]),
            Err(CliError::Conflict(_))
        ));
    }

    #[test]
    fn dump_bad_values() {
        assert!(matches!(
            dump(&["-p", "x"]),
            Err(CliError::InvalidValue { .. })
        ));
        assert!(matches!(
            dump(&["-F", "nope"]),
            Err(CliError::InvalidValue { .. })
        ));
        assert_eq!(
            dump(&["-h"]).unwrap_err(),
            CliError::MissingValue("-h".to_owned())
        );
        assert_eq!(
            dump(&["--nope"]).unwrap_err(),
            CliError::UnknownOption("--nope".to_owned())
        );
    }

    #[test]
    fn restore_options() {
        let options = restore(&[
            "-l",
            "-t",
            "users",
            "--table=public.orders",
            "--section=data",
            "-1",
            "-s",
            "-c",
            "--if-exists",
            "-O",
            "-x",
            "-C",
            "archive.dump",
        ])
        .unwrap();
        assert!(options.list);
        assert_eq!(options.tables, ["users", "public.orders"]);
        assert_eq!(options.sections, [Section::Data]);
        assert!(options.single_transaction);
        assert!(options.schema_only);
        assert!(options.clean);
        assert!(options.if_exists);
        assert!(options.no_owner);
        assert!(options.no_acl);
        assert!(options.create);
        assert_eq!(options.input, Some(PathBuf::from("archive.dump")));
    }

    #[test]
    fn restore_database_and_output() {
        let options = restore(&[
            "-d", "app", "-h", "db", "-p", "6000", "-U", "alice", "-f", "out.sql",
        ])
        .unwrap();
        assert_eq!(options.connection.database.as_deref(), Some("app"));
        assert_eq!(options.connection.host.as_deref(), Some("db"));
        assert_eq!(options.connection.port, Some(6000));
        assert_eq!(options.connection.user.as_deref(), Some("alice"));
        assert_eq!(options.file, Some(PathBuf::from("out.sql")));
    }

    #[test]
    fn restore_conflicts() {
        assert!(matches!(restore(&["-s", "-a"]), Err(CliError::Conflict(_))));
        assert!(matches!(
            restore(&["--if-exists"]),
            Err(CliError::Conflict(_))
        ));
        assert!(matches!(
            restore(&["-1", "-j", "2"]),
            Err(CliError::Conflict(_))
        ));
    }

    #[test]
    fn environment_fills_connection_defaults() {
        let env = |name: &str| match name {
            "PGHOST" => Some("envhost".to_owned()),
            "PGPORT" => Some("7777".to_owned()),
            "PGUSER" => Some("envuser".to_owned()),
            "PGDATABASE" => Some("envdb".to_owned()),
            "PGPASSWORD" => Some("secret".to_owned()),
            _ => None,
        };
        let params = ConnectionOptions::default().resolve(env);
        assert_eq!(params.host, "envhost");
        assert_eq!(params.port, 7777);
        assert_eq!(params.user, "envuser");
        assert_eq!(params.database, "envdb");
        assert_eq!(params.password.as_deref(), Some("secret"));
    }

    #[test]
    fn explicit_connection_options_win() {
        let options = dump(&["-h", "cli", "-p", "1111", "-U", "me", "-d", "mydb"]).unwrap();
        let env = |name: &str| match name {
            "PGHOST" => Some("envhost".to_owned()),
            "PGPORT" => Some("7777".to_owned()),
            "PGUSER" => Some("envuser".to_owned()),
            "PGDATABASE" => Some("envdb".to_owned()),
            _ => None,
        };
        let params = options.connection.resolve(env);
        assert_eq!(params.host, "cli");
        assert_eq!(params.port, 1111);
        assert_eq!(params.user, "me");
        assert_eq!(params.database, "mydb");
    }
}
