//! Command-line parsing for `psql`.
//!
//! [`Cli::parse_from`] is pure: it takes the arguments after the program name
//! and never reads the environment. [`Cli::resolve_connection`] fills in
//! defaults from `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE` and `PGPASSWORD`
//! through a caller-supplied lookup, which keeps both steps testable.

use std::fmt;
use std::path::PathBuf;

use crate::format::OutputFormat;

/// One thing to do after connecting, in command-line order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Run SQL given with `-c`/`--command`.
    Command(String),
    /// Run a script given with `-f`/`--file`.
    File(PathBuf),
}

/// A parsed command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cli {
    /// `-h`/`--host`.
    pub host: Option<String>,
    /// `-p`/`--port`.
    pub port: Option<u16>,
    /// `-U`/`--username`.
    pub username: Option<String>,
    /// `-d`/`--dbname`.
    pub dbname: Option<String>,
    /// `-c` and `-f` actions in the order they appeared.
    pub actions: Vec<Action>,
    /// `-W`/`--password`: prompt before connecting.
    pub prompt_password: bool,
    /// `-v name=value` assignments.
    pub variables: Vec<(String, String)>,
    /// `-X`: do not read `~/.psqlrc`.
    pub no_psqlrc: bool,
    /// Format selected by `-A` or `--csv`; `None` means aligned.
    pub format: Option<OutputFormat>,
    /// `-t`: tuples only.
    pub tuples_only: bool,
    /// `-q`: quiet.
    pub quiet: bool,
    /// `-n`/`--no-readline`: disable interactive line editing.
    pub no_readline: bool,
    /// `-a`/`--echo-all`: echo every input line.
    pub echo_all: bool,
    /// `-e`/`--echo-queries`: echo SQL sent to the server.
    pub echo_queries: bool,
    /// `-E`/`--echo-hidden`: echo queries issued by meta-commands.
    pub echo_hidden: bool,
    /// `-s`/`--single-step`: confirm each input line.
    pub single_step: bool,
    /// `-S`/`--single-line`: treat each line as a complete statement.
    pub single_line: bool,
    /// `-1`/`--single-transaction`: wrap the input in one transaction.
    pub single_transaction: bool,
    /// `-w`/`--no-password`: never prompt for a password.
    pub no_password: bool,
    /// `-l`/`--list`: list databases and exit.
    pub list_databases: bool,
    /// `--field-separator-zero`: use NUL between unaligned fields.
    pub field_separator_zero: bool,
    /// `--record-separator-zero`: use NUL between unaligned records.
    pub record_separator_zero: bool,
    /// Topic of `--help=commands|variables|options`.
    pub help_topic: Option<String>,
    /// Raw `-P key=value` settings.
    pub print_options: Vec<(String, String)>,
    /// `--version`.
    pub show_version: bool,
    /// `--help`.
    pub show_help: bool,
}

/// The connection parameters after applying defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionParams {
    /// Server host name, IP address or Unix socket path.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Role name.
    pub user: String,
    /// Database name.
    pub database: String,
    /// Password, if one was supplied up front.
    pub password: Option<String>,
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
    /// A non-option argument was given.
    UnexpectedArgument(String),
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
            Self::UnexpectedArgument(argument) => {
                write!(f, "unexpected argument '{argument}'")
            }
        }
    }
}

impl std::error::Error for CliError {}

impl Cli {
    /// Parses arguments that follow the program name.
    ///
    /// # Errors
    ///
    /// Returns a [`CliError`] for an unknown option, a missing option value, a
    /// bad port number or an unexpected positional argument.
    pub fn parse_from<I, S>(arguments: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let arguments: Vec<String> = arguments.into_iter().map(Into::into).collect();
        let mut cli = Self::default();
        let mut index = 0;
        while index < arguments.len() {
            let argument = &arguments[index];
            index += 1;
            if let Some(long) = argument.strip_prefix("--") {
                if long.is_empty() {
                    if let Some(extra) = arguments.get(index) {
                        return Err(CliError::UnexpectedArgument(extra.clone()));
                    }
                    break;
                }
                let (name, inline) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_owned())),
                    None => (long, None),
                };
                cli.apply_long(name, inline, &arguments, &mut index)?;
            } else if argument.len() > 1 && argument.starts_with('-') {
                cli.apply_short(argument, &arguments, &mut index)?;
            } else {
                return Err(CliError::UnexpectedArgument(argument.clone()));
            }
        }
        Ok(cli)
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
            "host" => self.host = Some(take_value(inline, arguments, index, &option)?),
            "port" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.port = Some(parse_port(&option, &value)?);
            }
            "username" => self.username = Some(take_value(inline, arguments, index, &option)?),
            "dbname" => self.dbname = Some(take_value(inline, arguments, index, &option)?),
            "command" => self.actions.push(Action::Command(take_value(
                inline, arguments, index, &option,
            )?)),
            "file" => self.actions.push(Action::File(PathBuf::from(take_value(
                inline, arguments, index, &option,
            )?))),
            "variable" | "set" => self.variables.push(parse_assignment(&take_value(
                inline, arguments, index, &option,
            )?)),
            "pset" => {
                let value = take_value(inline, arguments, index, &option)?;
                self.print_options.push(parse_assignment(&value));
            }
            "password" => {
                reject_inline(inline, &option)?;
                self.prompt_password = true;
            }
            "no-password" => {
                reject_inline(inline, &option)?;
                self.no_password = true;
            }
            "echo-all" => {
                reject_inline(inline, &option)?;
                self.echo_all = true;
            }
            "echo-queries" => {
                reject_inline(inline, &option)?;
                self.echo_queries = true;
            }
            "echo-hidden" => {
                reject_inline(inline, &option)?;
                self.echo_hidden = true;
            }
            "single-step" => {
                reject_inline(inline, &option)?;
                self.single_step = true;
            }
            "single-line" => {
                reject_inline(inline, &option)?;
                self.single_line = true;
            }
            "single-transaction" => {
                reject_inline(inline, &option)?;
                self.single_transaction = true;
            }
            "field-separator-zero" => {
                reject_inline(inline, &option)?;
                self.field_separator_zero = true;
            }
            "record-separator-zero" => {
                reject_inline(inline, &option)?;
                self.record_separator_zero = true;
            }
            "list" => {
                reject_inline(inline, &option)?;
                self.list_databases = true;
            }
            "no-psqlrc" => {
                reject_inline(inline, &option)?;
                self.no_psqlrc = true;
            }
            "no-readline" => {
                reject_inline(inline, &option)?;
                self.no_readline = true;
            }
            "csv" => {
                reject_inline(inline, &option)?;
                self.format = Some(OutputFormat::Csv);
            }
            "html" => {
                reject_inline(inline, &option)?;
                self.format = Some(OutputFormat::Html);
            }
            "markdown" => {
                reject_inline(inline, &option)?;
                self.format = Some(OutputFormat::Markdown);
            }
            "expanded" => {
                reject_inline(inline, &option)?;
                self.format = Some(OutputFormat::Expanded);
            }
            "unaligned" | "no-align" => {
                reject_inline(inline, &option)?;
                self.format = Some(OutputFormat::Unaligned);
            }
            "tuples-only" => {
                reject_inline(inline, &option)?;
                self.tuples_only = true;
            }
            "quiet" => {
                reject_inline(inline, &option)?;
                self.quiet = true;
            }
            "help" => {
                self.show_help = true;
                if let Some(topic) = inline {
                    match topic.as_str() {
                        "commands" | "variables" | "options" => {
                            self.help_topic = Some(topic);
                        }
                        other => {
                            return Err(CliError::InvalidValue {
                                option: option.clone(),
                                value: other.to_owned(),
                                expected: "commands, variables or options",
                            });
                        }
                    }
                }
            }
            "version" => {
                reject_inline(inline, &option)?;
                self.show_version = true;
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
                'W' => self.prompt_password = true,
                'w' => self.no_password = true,
                'X' => self.no_psqlrc = true,
                'A' => self.format = Some(OutputFormat::Unaligned),
                'H' => self.format = Some(OutputFormat::Html),
                't' => self.tuples_only = true,
                'q' => self.quiet = true,
                'n' => self.no_readline = true,
                'a' => self.echo_all = true,
                'e' => self.echo_queries = true,
                'E' => self.echo_hidden = true,
                's' => self.single_step = true,
                'S' => self.single_line = true,
                '1' => self.single_transaction = true,
                'l' => self.list_databases = true,
                'x' => self.format = Some(OutputFormat::Expanded),
                'z' => self.field_separator_zero = true,
                '0' => self.record_separator_zero = true,
                'h' | 'p' | 'U' | 'd' | 'c' | 'f' | 'v' | 'P' => {
                    let attached: String = chars[position..].iter().collect();
                    let value = if attached.is_empty() {
                        take_next(arguments, index, &option)?
                    } else {
                        position = chars.len();
                        attached
                    };
                    match flag {
                        'h' => self.host = Some(value),
                        'p' => self.port = Some(parse_port(&option, &value)?),
                        'U' => self.username = Some(value),
                        'd' => self.dbname = Some(value),
                        'c' => self.actions.push(Action::Command(value)),
                        'f' => self.actions.push(Action::File(PathBuf::from(value))),
                        'v' => self.variables.push(parse_assignment(&value)),
                        'P' => self.print_options.push(parse_assignment(&value)),
                        _ => unreachable!(),
                    }
                }
                other => return Err(CliError::UnknownOption(format!("-{other}"))),
            }
        }
        Ok(())
    }

    /// Resolves connection parameters using `env` for unset options.
    ///
    /// `-W` deliberately discards `PGPASSWORD` so the password is prompted.
    #[must_use]
    pub fn resolve_connection<F>(&self, env: F) -> ConnectionParams
    where
        F: Fn(&str) -> Option<String>,
    {
        let host = self
            .host
            .clone()
            .or_else(|| env("PGHOST"))
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let port = self
            .port
            .or_else(|| env("PGPORT").and_then(|value| value.parse().ok()))
            .unwrap_or(5432);
        let user = self
            .username
            .clone()
            .or_else(|| env("PGUSER"))
            .or_else(|| env("USER"))
            .or_else(|| env("USERNAME"))
            .unwrap_or_else(|| "postgres".to_owned());
        let database = self
            .dbname
            .clone()
            .or_else(|| env("PGDATABASE"))
            .unwrap_or_else(|| user.clone());
        let password = if self.prompt_password {
            None
        } else {
            env("PGPASSWORD")
        };
        ConnectionParams {
            host,
            port,
            user,
            database,
            password,
        }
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

fn parse_assignment(value: &str) -> (String, String) {
    match value.split_once('=') {
        Some((name, assigned)) => (name.to_owned(), assigned.to_owned()),
        None => (value.to_owned(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Cli, CliError> {
        Cli::parse_from(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn empty_command_line_has_defaults() {
        let cli = parse(&[]).unwrap();
        assert_eq!(cli, Cli::default());
        let params = cli.resolve_connection(no_env);
        assert_eq!(params.host, "127.0.0.1");
        assert_eq!(params.port, 5432);
        assert_eq!(params.user, "postgres");
        assert_eq!(params.database, "postgres");
        assert_eq!(params.password, None);
    }

    #[test]
    fn short_options_take_values() {
        let cli = parse(&["-h", "db.example", "-p", "6543", "-U", "alice", "-d", "app"]).unwrap();
        assert_eq!(cli.host.as_deref(), Some("db.example"));
        assert_eq!(cli.port, Some(6543));
        assert_eq!(cli.username.as_deref(), Some("alice"));
        assert_eq!(cli.dbname.as_deref(), Some("app"));
    }

    #[test]
    fn attached_short_values_and_clusters() {
        let cli = parse(&["-Atq", "-p5433", "-Ualice"]).unwrap();
        assert_eq!(cli.format, Some(OutputFormat::Unaligned));
        assert!(cli.tuples_only);
        assert!(cli.quiet);
        assert_eq!(cli.port, Some(5433));
        assert_eq!(cli.username.as_deref(), Some("alice"));
    }

    #[test]
    fn long_options_with_equals() {
        let cli = parse(&["--host=db", "--port=1234", "--username=bob", "--dbname=app"]).unwrap();
        assert_eq!(cli.host.as_deref(), Some("db"));
        assert_eq!(cli.port, Some(1234));
        assert_eq!(cli.username.as_deref(), Some("bob"));
        assert_eq!(cli.dbname.as_deref(), Some("app"));
    }

    #[test]
    fn actions_keep_their_order() {
        let cli = parse(&["-c", "SELECT 1", "-f", "a.sql", "--command=SELECT 2"]).unwrap();
        assert_eq!(
            cli.actions,
            vec![
                Action::Command("SELECT 1".to_owned()),
                Action::File(PathBuf::from("a.sql")),
                Action::Command("SELECT 2".to_owned()),
            ]
        );
    }

    #[test]
    fn variables_and_print_options() {
        let cli = parse(&["-v", "foo=bar", "-v", "empty", "-P", "pager=off"]).unwrap();
        assert_eq!(
            cli.variables,
            vec![
                ("foo".to_owned(), "bar".to_owned()),
                ("empty".to_owned(), String::new()),
            ]
        );
        assert_eq!(
            cli.print_options,
            vec![("pager".to_owned(), "off".to_owned())]
        );
    }

    #[test]
    fn flags() {
        let cli = parse(&["-W", "-X", "-A", "-t", "-q", "-n", "--csv"]).unwrap();
        assert!(cli.prompt_password);
        assert!(cli.no_psqlrc);
        assert_eq!(cli.format, Some(OutputFormat::Csv));
        assert!(cli.tuples_only);
        assert!(cli.quiet);
        assert!(cli.no_readline);
        assert!(parse(&["--no-readline"]).unwrap().no_readline);

        let scripted = parse(&["-a", "-e", "-E", "-s", "-S", "-1", "-w", "-l", "-x"]).unwrap();
        assert!(scripted.echo_all);
        assert!(scripted.echo_queries);
        assert!(scripted.echo_hidden);
        assert!(scripted.single_step);
        assert!(scripted.single_line);
        assert!(scripted.single_transaction);
        assert!(scripted.no_password);
        assert!(scripted.list_databases);
        assert_eq!(scripted.format, Some(OutputFormat::Expanded));
    }

    #[test]
    fn long_format_and_separator_flags() {
        let cli = parse(&[
            "--html",
            "--field-separator-zero",
            "--record-separator-zero",
            "--single-transaction",
            "--echo-all",
            "--echo-queries",
            "--echo-hidden",
            "--single-step",
            "--single-line",
            "--no-password",
            "--list",
        ])
        .unwrap();
        assert_eq!(cli.format, Some(OutputFormat::Html));
        assert!(cli.field_separator_zero);
        assert!(cli.record_separator_zero);
        assert!(cli.single_transaction);
        assert!(cli.echo_all);
        assert!(cli.echo_queries);
        assert!(cli.echo_hidden);
        assert!(cli.single_step);
        assert!(cli.single_line);
        assert!(cli.no_password);
        assert!(cli.list_databases);
    }

    #[test]
    fn set_is_an_alias_for_variable() {
        assert_eq!(
            parse(&["--set", "ON_ERROR_STOP=on"]).unwrap().variables,
            vec![("ON_ERROR_STOP".to_owned(), "on".to_owned())]
        );
    }

    #[test]
    fn help_and_version() {
        assert!(parse(&["--help"]).unwrap().show_help);
        assert_eq!(
            parse(&["--help=commands"]).unwrap().help_topic.as_deref(),
            Some("commands")
        );
        assert_eq!(
            parse(&["--help=variables"]).unwrap().help_topic.as_deref(),
            Some("variables")
        );
        assert_eq!(
            parse(&["--help=options"]).unwrap().help_topic.as_deref(),
            Some("options")
        );
        assert!(parse(&["--help=nope"]).is_err());
        assert!(parse(&["--version"]).unwrap().show_version);
    }

    #[test]
    fn unknown_option_is_an_error() {
        assert_eq!(
            parse(&["-Z"]).unwrap_err(),
            CliError::UnknownOption("-Z".to_owned())
        );
        assert_eq!(
            parse(&["--nope"]).unwrap_err(),
            CliError::UnknownOption("--nope".to_owned())
        );
    }

    #[test]
    fn missing_value_is_an_error() {
        assert_eq!(
            parse(&["-h"]).unwrap_err(),
            CliError::MissingValue("-h".to_owned())
        );
        assert_eq!(
            parse(&["--host"]).unwrap_err(),
            CliError::MissingValue("--host".to_owned())
        );
    }

    #[test]
    fn bad_port_is_an_error() {
        let error = parse(&["-p", "not-a-port"]).unwrap_err();
        assert!(matches!(error, CliError::InvalidValue { .. }));
        assert!(error.to_string().contains("port number"));
    }

    #[test]
    fn positional_argument_is_an_error() {
        assert_eq!(
            parse(&["app"]).unwrap_err(),
            CliError::UnexpectedArgument("app".to_owned())
        );
    }

    #[test]
    fn environment_fills_defaults() {
        let cli = parse(&[]).unwrap();
        let env = |name: &str| match name {
            "PGHOST" => Some("envhost".to_owned()),
            "PGPORT" => Some("7777".to_owned()),
            "PGUSER" => Some("envuser".to_owned()),
            "PGDATABASE" => Some("envdb".to_owned()),
            "PGPASSWORD" => Some("secret".to_owned()),
            _ => None,
        };
        let params = cli.resolve_connection(env);
        assert_eq!(params.host, "envhost");
        assert_eq!(params.port, 7777);
        assert_eq!(params.user, "envuser");
        assert_eq!(params.database, "envdb");
        assert_eq!(params.password.as_deref(), Some("secret"));
    }

    #[test]
    fn explicit_options_win_over_environment() {
        let cli = parse(&["-h", "cli", "-p", "1111", "-U", "me", "-d", "mydb"]).unwrap();
        let env = |name: &str| match name {
            "PGHOST" => Some("envhost".to_owned()),
            "PGPORT" => Some("7777".to_owned()),
            "PGUSER" => Some("envuser".to_owned()),
            "PGDATABASE" => Some("envdb".to_owned()),
            _ => None,
        };
        let params = cli.resolve_connection(env);
        assert_eq!(params.host, "cli");
        assert_eq!(params.port, 1111);
        assert_eq!(params.user, "me");
        assert_eq!(params.database, "mydb");
    }

    #[test]
    fn force_password_prompt_ignores_pgpassword() {
        let cli = parse(&["-W"]).unwrap();
        let env = |name: &str| (name == "PGPASSWORD").then(|| "secret".to_owned());
        assert_eq!(cli.resolve_connection(env).password, None);
    }

    #[test]
    fn database_defaults_to_user() {
        let cli = parse(&["-U", "alice"]).unwrap();
        assert_eq!(cli.resolve_connection(no_env).database, "alice");
    }
}
