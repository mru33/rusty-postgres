//! Command-line parsing for `initdb`.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::error::InitdbError;

/// The authentication method written to `pg_hba.conf`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    /// Accept every connection that matches the rule.
    Trust,
    /// Require a SCRAM-SHA-256 password exchange.
    ScramSha256,
}

impl AuthMethod {
    /// Parses `trust` or `scram-sha-256` (case-insensitive).
    pub fn parse(value: &str) -> Result<Self, InitdbError> {
        match value.to_ascii_lowercase().as_str() {
            "trust" => Ok(Self::Trust),
            "scram-sha-256" => Ok(Self::ScramSha256),
            other => Err(InitdbError::InvalidOption(format!(
                "authentication method \"{other}\" is not supported; use trust or scram-sha-256"
            ))),
        }
    }

    /// The spelling used in `pg_hba.conf`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trust => "trust",
            Self::ScramSha256 => "scram-sha-256",
        }
    }
}

/// The server encoding chosen at bootstrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// UTF-8, the only encoding supported so far.
    Utf8,
}

impl Encoding {
    /// Parses an encoding name.
    ///
    /// `UTF8` and `UTF-8` are accepted, in any case. Any other encoding is
    /// rejected because the server currently only speaks UTF-8.
    pub fn parse(value: &str) -> Result<Self, InitdbError> {
        match value.to_ascii_uppercase().as_str() {
            "UTF8" | "UTF-8" => Ok(Self::Utf8),
            other => Err(InitdbError::InvalidOption(format!(
                "encoding \"{other}\" is not supported; only UTF8 is available"
            ))),
        }
    }

    /// The canonical PostgreSQL encoding name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF8",
        }
    }

    /// The numeric `pg_database.encoding` value.
    pub const fn code(self) -> u32 {
        match self {
            // PG_UTF8, as defined by rusty_catalog.
            Self::Utf8 => rusty_catalog::ENCODING_UTF8,
        }
    }
}

/// Parsed `initdb` options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// The data directory (`-D`/`--pgdata`).
    pub pgdata: PathBuf,
    /// The superuser name, or `None` to use the current OS user.
    pub username: Option<String>,
    /// Authentication for local socket connections.
    pub auth_local: AuthMethod,
    /// Authentication for TCP/IP connections.
    pub auth_host: AuthMethod,
    /// The database encoding.
    pub encoding: Encoding,
    /// Whether to use the C locale.
    pub no_locale: bool,
    /// An explicit locale name, or `None` to use the default.
    pub locale: Option<String>,
    /// Whether heap pages carry data checksums.
    pub data_checksums: bool,
    /// Whether to read a superuser password from standard input.
    pub pwprompt: bool,
    /// Whether to proceed when the data directory is not empty.
    pub force: bool,
}

impl Options {
    /// Returns options with every default applied, given a data directory.
    pub fn with_pgdata(pgdata: impl Into<PathBuf>) -> Self {
        Self {
            pgdata: pgdata.into(),
            username: None,
            auth_local: AuthMethod::Trust,
            auth_host: AuthMethod::ScramSha256,
            encoding: Encoding::Utf8,
            no_locale: false,
            locale: None,
            data_checksums: true,
            pwprompt: false,
            force: false,
        }
    }
}

/// What the command line asked the tool to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Create a data directory with these options.
    Run(Options),
    /// Print the help text and exit successfully.
    Help,
    /// Print the version and exit successfully.
    Version,
}

/// The help text printed by `-h`/`--help`.
pub const HELP: &str = "\
initdb initializes a Rusty PostgreSQL database cluster.

Usage:
  initdb [OPTION]... -D DIRECTORY

Options:
  -D, --pgdata=DIRECTORY   location of the database storage area (required)
  -U, --username=NAME      database superuser name (default: current OS user)
      --auth=METHOD        authentication method for local and host connections
                           (trust or scram-sha-256)
      --auth-local=METHOD  authentication method for local socket connections
                           (default: trust)
      --auth-host=METHOD   authentication method for TCP connections
                           (default: scram-sha-256)
  -E, --encoding=ENCODING  database encoding (only UTF8 is supported)
      --locale=LOCALE      locale for the database (default: C)
      --no-locale          use the C locale
  -k, --data-checksums     enable data page checksums (default: on)
      --no-data-checksums  disable data page checksums
  -W, --pwprompt           prompt for the superuser password
      --force              proceed even if DIRECTORY is not empty
  -h, --help               show this help, then exit
  -V, --version            output version information, then exit

The superuser password is read from standard input. When standard input is a
terminal the typed password is echoed, because terminal echo control is not
available; pipe the password in to keep it out of the terminal history.

initdb refuses to run as root. The data directory is created with mode 0700
and is owned by the invoking user.
";

/// The version line printed by `-V`/`--version`.
pub fn version() -> String {
    format!("initdb (Rusty PostgreSQL) {}", env!("CARGO_PKG_VERSION"))
}

/// Parses arguments, excluding the program name.
///
/// Long options accept both `--name value` and `--name=value`; short options
/// accept `-X value`. For options that take a path the separate form keeps
/// non-UTF-8 file names intact.
pub fn parse<I>(args: I) -> Result<Command, InitdbError>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let mut options = Options::with_pgdata(PathBuf::new());
    let mut pgdata: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let text = arg.to_str();
        match text {
            Some(flag @ ("-D" | "--pgdata")) => {
                let value = next_value(&args, &mut index, flag)?;
                pgdata = Some(PathBuf::from(value));
            }
            Some(flag @ ("-U" | "--username")) => {
                let value = next_value(&args, &mut index, flag)?;
                options.username = Some(utf8(value, "--username")?);
            }
            Some("--auth") => {
                let value = next_value(&args, &mut index, "--auth")?;
                let method = AuthMethod::parse(&utf8(value, "--auth")?)?;
                options.auth_local = method;
                options.auth_host = method;
            }
            Some("--auth-local") => {
                let value = next_value(&args, &mut index, "--auth-local")?;
                options.auth_local = AuthMethod::parse(&utf8(value, "--auth-local")?)?;
            }
            Some("--auth-host") => {
                let value = next_value(&args, &mut index, "--auth-host")?;
                options.auth_host = AuthMethod::parse(&utf8(value, "--auth-host")?)?;
            }
            Some(flag @ ("-E" | "--encoding")) => {
                let value = next_value(&args, &mut index, flag)?;
                options.encoding = Encoding::parse(&utf8(value, "--encoding")?)?;
            }
            Some("--locale") => {
                let value = next_value(&args, &mut index, "--locale")?;
                options.locale = Some(locale(utf8(value, "--locale")?)?);
            }
            Some("-W" | "--pwprompt") => options.pwprompt = true,
            Some("--no-locale") => options.no_locale = true,
            Some("-k" | "--data-checksums") => options.data_checksums = true,
            Some("--no-data-checksums") => options.data_checksums = false,
            Some("--force") => options.force = true,
            Some("-h" | "--help" | "-?") => return Ok(Command::Help),
            Some("-V" | "--version") => return Ok(Command::Version),
            Some(other) => {
                if let Some(value) = other.strip_prefix("--pgdata=") {
                    pgdata = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--username=") {
                    options.username = Some(value.to_owned());
                } else if let Some(value) = other.strip_prefix("--auth=") {
                    let method = AuthMethod::parse(value)?;
                    options.auth_local = method;
                    options.auth_host = method;
                } else if let Some(value) = other.strip_prefix("--auth-local=") {
                    options.auth_local = AuthMethod::parse(value)?;
                } else if let Some(value) = other.strip_prefix("--auth-host=") {
                    options.auth_host = AuthMethod::parse(value)?;
                } else if let Some(value) = other.strip_prefix("--encoding=") {
                    options.encoding = Encoding::parse(value)?;
                } else if let Some(value) = other.strip_prefix("--locale=") {
                    options.locale = Some(locale(value.to_owned())?);
                } else {
                    return Err(InitdbError::InvalidOption(format!(
                        "unrecognized option \"{other}\""
                    )));
                }
            }
            None => {
                return Err(InitdbError::InvalidOption(
                    "arguments must be valid UTF-8 unless used as a -D value".to_owned(),
                ));
            }
        }
        index += 1;
    }
    options.pgdata = pgdata.ok_or(InitdbError::MissingDataDirectory)?;
    Ok(Command::Run(options))
}

fn next_value(args: &[OsString], index: &mut usize, option: &str) -> Result<OsString, InitdbError> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| InitdbError::InvalidOption(format!("option {option} requires a value")))
}

fn utf8(value: OsString, option: &str) -> Result<String, InitdbError> {
    value.into_string().map_err(|_| {
        InitdbError::InvalidOption(format!("the value of {option} must be valid UTF-8"))
    })
}

fn locale(value: String) -> Result<String, InitdbError> {
    if value.is_empty() {
        return Err(InitdbError::InvalidOption(
            "the locale must not be empty".to_owned(),
        ));
    }
    if value.contains(['\0', '\n', '\r']) {
        return Err(InitdbError::InvalidOption(
            "the locale must not contain NUL or line breaks".to_owned(),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{AuthMethod, Command, Encoding, Options, parse};
    use crate::error::InitdbError;
    use std::ffi::OsString;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn minimal_command_line_uses_documented_defaults() {
        let command = parse(args(&["-D", "/tmp/data"])).unwrap();
        let Command::Run(options) = command else {
            panic!("expected a run command");
        };
        assert_eq!(options, Options::with_pgdata("/tmp/data"));
        assert_eq!(options.auth_local, AuthMethod::Trust);
        assert_eq!(options.auth_host, AuthMethod::ScramSha256);
        assert_eq!(options.encoding, Encoding::Utf8);
    }

    #[test]
    fn missing_data_directory_is_rejected() {
        let err = parse(args(&["-U", "alice"])).unwrap_err();
        assert!(matches!(err, InitdbError::MissingDataDirectory));
    }

    #[test]
    fn help_and_version_short_circuit() {
        assert_eq!(parse(args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(args(&["-h"])).unwrap(), Command::Help);
        assert_eq!(parse(args(&["--version"])).unwrap(), Command::Version);
        assert_eq!(parse(args(&["-V"])).unwrap(), Command::Version);
    }

    #[test]
    fn long_options_accept_both_value_forms() {
        let command = parse(args(&[
            "--pgdata=/tmp/a",
            "--username=alice",
            "--auth=scram-sha-256",
            "--encoding=UTF-8",
        ]))
        .unwrap();
        let Command::Run(options) = command else {
            panic!("expected a run command");
        };
        assert_eq!(options.pgdata, std::path::Path::new("/tmp/a"));
        assert_eq!(options.username.as_deref(), Some("alice"));
        assert_eq!(options.auth_local, AuthMethod::ScramSha256);
        assert_eq!(options.auth_host, AuthMethod::ScramSha256);
        assert_eq!(options.encoding, Encoding::Utf8);
    }

    #[test]
    fn auth_local_and_host_can_be_set_independently() {
        let command = parse(args(&[
            "-D",
            "/tmp/a",
            "--auth-local=scram-sha-256",
            "--auth-host=trust",
        ]))
        .unwrap();
        let Command::Run(options) = command else {
            panic!("expected a run command");
        };
        assert_eq!(options.auth_local, AuthMethod::ScramSha256);
        assert_eq!(options.auth_host, AuthMethod::Trust);
    }

    #[test]
    fn flags_are_recorded() {
        let command = parse(args(&["-D", "/tmp/a", "-W", "--no-locale", "--force"])).unwrap();
        let Command::Run(options) = command else {
            panic!("expected a run command");
        };
        assert!(options.pwprompt);
        assert!(options.no_locale);
        assert!(options.force);
    }

    #[test]
    fn unsupported_auth_and_encoding_are_rejected() {
        assert!(matches!(
            parse(args(&["-D", "/tmp/a", "--auth=md5"])),
            Err(InitdbError::InvalidOption(_))
        ));
        assert!(matches!(
            parse(args(&["-D", "/tmp/a", "-E", "LATIN1"])),
            Err(InitdbError::InvalidOption(_))
        ));
    }

    #[test]
    fn option_without_value_is_rejected() {
        assert!(matches!(
            parse(args(&["-D"])),
            Err(InitdbError::InvalidOption(_))
        ));
    }

    #[test]
    fn unknown_option_is_rejected() {
        assert!(matches!(
            parse(args(&["-D", "/tmp/a", "--bogus"])),
            Err(InitdbError::InvalidOption(_))
        ));
    }

    #[test]
    fn checksums_default_on_and_can_be_disabled() {
        let Command::Run(defaults) = parse(args(&["-D", "/tmp/a"])).unwrap() else {
            panic!("expected a run command");
        };
        assert!(defaults.data_checksums);
        let Command::Run(disabled) = parse(args(&["-D", "/tmp/a", "--no-data-checksums"])).unwrap()
        else {
            panic!("expected a run command");
        };
        assert!(!disabled.data_checksums);
        let Command::Run(enabled) = parse(args(&["-D", "/tmp/a", "-k"])).unwrap() else {
            panic!("expected a run command");
        };
        assert!(enabled.data_checksums);
    }

    #[test]
    fn locale_is_recorded_and_validated() {
        let Command::Run(options) = parse(args(&["-D", "/tmp/a", "--locale=en_US.UTF-8"])).unwrap()
        else {
            panic!("expected a run command");
        };
        assert_eq!(options.locale.as_deref(), Some("en_US.UTF-8"));
        let Command::Run(separate) = parse(args(&["-D", "/tmp/a", "--locale", "C"])).unwrap()
        else {
            panic!("expected a run command");
        };
        assert_eq!(separate.locale.as_deref(), Some("C"));
        assert!(matches!(
            parse(args(&["-D", "/tmp/a", "--locale="])),
            Err(InitdbError::InvalidOption(_))
        ));
        assert!(matches!(
            parse(args(&["-D", "/tmp/a", "--locale=a\nb"])),
            Err(InitdbError::InvalidOption(_))
        ));
    }
}
