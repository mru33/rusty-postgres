//! Server configuration and command-line parsing.
//!
//! [`Config`] is a thin wrapper around a [`GucMap`]: every command-line option
//! is expressed as a run-time parameter, so `-p 5433` and `-c port=5433` are
//! exactly equivalent and `SHOW port` reflects whichever was used last.
//!
//! # Command line
//!
//! ```text
//! postgres [-D DIR] [-p PORT] [-k DIR] [-c NAME=VALUE]... [-h ADDRS]
//! ```
//!
//! Unknown options are rejected with a message instead of being ignored.

use std::fmt;
use std::path::PathBuf;

use crate::guc::{GucError, GucMap, GucSource};

/// Default TCP port, matching PostgreSQL.
pub const DEFAULT_PORT: u16 = 5432;

/// Short help text printed for `--help`.
pub const USAGE: &str = "\
postgres - Rusty PostgreSQL server

Usage:
  postgres [OPTIONS]

Options:
  -D, --data-dir DIR        database directory (created if missing)
  -p, --port PORT           TCP port to listen on (default 5432)
  -k, --socket-dir DIR      directory for the Unix-domain socket
  -c, --config NAME=VALUE   set a run-time parameter (repeatable)
  -h, --listen-addresses A  comma-separated addresses (default 127.0.0.1)
  -V, --version            print the version and exit
      --help               print this help and exit

Trust authentication is used for local connections in this phase. Remote
connections are refused until TLS lands.";

/// A request parsed from the command line.
#[derive(Debug)]
pub enum CliAction {
    /// Start the server with this configuration.
    Run(Config),
    /// Print [`USAGE`] and exit.
    Help,
    /// Print [`crate::version::version_line`] and exit.
    Version,
}

/// A command-line error, already formatted for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError {
    /// Human-readable description.
    pub message: String,
}

impl CliError {
    /// Creates an error with `message`.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl From<GucError> for CliError {
    fn from(error: GucError) -> Self {
        Self::new(error.to_string())
    }
}

/// A validated server configuration.
#[derive(Clone, Debug)]
pub struct Config {
    gucs: GucMap,
}

impl Config {
    /// Creates a configuration with every parameter at its default.
    #[must_use]
    pub fn new() -> Self {
        Self {
            gucs: GucMap::with_defaults(),
        }
    }

    /// Returns the parameter map.
    #[must_use]
    pub fn gucs(&self) -> &GucMap {
        &self.gucs
    }

    /// Returns the mutable parameter map.
    pub fn gucs_mut(&mut self) -> &mut GucMap {
        &mut self.gucs
    }

    /// Sets a parameter as if it came from the command line.
    ///
    /// # Errors
    ///
    /// Returns a [`GucError`] for unknown names, read-only parameters and
    /// invalid values.
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), GucError> {
        self.gucs.set(name, value, GucSource::CommandLine)
    }

    /// The configured TCP port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.gucs
            .get("port")
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_PORT)
    }

    /// The configured listen addresses, split on commas.
    ///
    /// An empty setting disables TCP entirely.
    #[must_use]
    pub fn listen_addresses(&self) -> Vec<String> {
        self.gucs
            .get("listen_addresses")
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// The directory for the Unix-domain socket, if configured.
    #[must_use]
    pub fn socket_dir(&self) -> Option<PathBuf> {
        let value = self.gucs.get("unix_socket_directories")?;
        if value.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(value.split(',').next()?.trim()))
        }
    }

    /// The data directory, if configured.
    #[must_use]
    pub fn data_dir(&self) -> Option<PathBuf> {
        let value = self.gucs.get("data_directory")?;
        if value.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(value))
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses command-line arguments (without the program name).
///
/// # Errors
///
/// Returns a [`CliError`] for unknown options, missing option values,
/// malformed `-c` values and invalid parameter settings.
pub fn parse_args<I, S>(args: I) -> Result<CliAction, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    let mut config = Config::new();
    let mut index = 0;

    while index < args.len() {
        let raw = args[index].clone();
        if raw == "--help" {
            return Ok(CliAction::Help);
        }
        if raw == "--version" || raw == "-V" {
            return Ok(CliAction::Version);
        }

        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (raw.clone(), None),
        };

        let takes_value = matches!(
            flag.as_str(),
            "-D" | "--data-dir"
                | "-p"
                | "--port"
                | "-k"
                | "--socket-dir"
                | "-c"
                | "--config"
                | "-h"
                | "--listen-addresses"
        );
        if !takes_value {
            return Err(CliError::new(format!(
                "unrecognized option '{raw}'\nTry \"postgres --help\" for more information."
            )));
        }

        let value = match inline {
            Some(value) => value,
            None => {
                index += 1;
                args.get(index)
                    .cloned()
                    .ok_or_else(|| CliError::new(format!("option '{flag}' requires a value")))?
            }
        };

        match flag.as_str() {
            "-D" | "--data-dir" => config.set("data_directory", &value)?,
            "-p" | "--port" => config.set("port", &value)?,
            "-k" | "--socket-dir" => config.set("unix_socket_directories", &value)?,
            "-h" | "--listen-addresses" => config.set("listen_addresses", &value)?,
            "-c" | "--config" => {
                let (name, value) = value.split_once('=').ok_or_else(|| {
                    CliError::new(format!(
                        "invalid value '{value}' for -c: expected NAME=VALUE"
                    ))
                })?;
                config.set(name.trim(), value.trim())?;
            }
            other => {
                return Err(CliError::new(format!("unrecognized option '{other}'")));
            }
        }

        index += 1;
    }

    Ok(CliAction::Run(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Config {
        match parse_args(args.iter().copied()).unwrap() {
            CliAction::Run(config) => config,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn defaults_match_postgresql() {
        let config = run(&[]);
        assert_eq!(config.port(), 5432);
        assert_eq!(config.listen_addresses(), vec!["127.0.0.1"]);
        assert_eq!(config.data_dir(), None);
        assert!(config.socket_dir().is_some());
    }

    #[test]
    fn options_set_parameters() {
        let config = run(&[
            "-D",
            "/tmp/data",
            "-p",
            "6000",
            "-k",
            "/tmp/sockets",
            "-h",
            "127.0.0.1,10.0.0.5",
            "-c",
            "log_statement=none",
        ]);
        assert_eq!(config.port(), 6000);
        assert_eq!(config.data_dir(), Some(PathBuf::from("/tmp/data")));
        assert_eq!(config.socket_dir(), Some(PathBuf::from("/tmp/sockets")));
        assert_eq!(
            config.listen_addresses(),
            vec!["127.0.0.1".to_owned(), "10.0.0.5".to_owned()]
        );
        assert_eq!(config.gucs().get("log_statement"), Some("none"));
    }

    #[test]
    fn long_options_accept_equals_form() {
        let config = run(&["--port=6001", "--data-dir=/tmp/d", "--listen-addresses=*"]);
        assert_eq!(config.port(), 6001);
        assert_eq!(config.data_dir(), Some(PathBuf::from("/tmp/d")));
        assert_eq!(config.listen_addresses(), vec!["*"]);
    }

    #[test]
    fn last_setting_wins() {
        let config = run(&["-p", "6000", "-c", "port=6002"]);
        assert_eq!(config.port(), 6002);
    }

    #[test]
    fn help_and_version_short_circuit() {
        assert!(matches!(parse_args(["--help"]).unwrap(), CliAction::Help));
        assert!(matches!(parse_args(["-V"]).unwrap(), CliAction::Version));
    }

    #[test]
    fn unknown_options_are_rejected() {
        let error = parse_args(["--nope"]).unwrap_err();
        assert!(error.message.contains("unrecognized option"));
        let error = parse_args(["-z"]).unwrap_err();
        assert!(error.message.contains("unrecognized option"));
        let error = parse_args(["extra"]).unwrap_err();
        assert!(error.message.contains("unrecognized option"));
    }

    #[test]
    fn missing_values_are_rejected() {
        let error = parse_args(["-p"]).unwrap_err();
        assert!(error.message.contains("requires a value"));
    }

    #[test]
    fn malformed_config_values_are_rejected() {
        let error = parse_args(["-c", "port"]).unwrap_err();
        assert!(error.message.contains("NAME=VALUE"));
        let error = parse_args(["-c", "port=notanumber"]).unwrap_err();
        assert!(error.message.contains("invalid value"));
        let error = parse_args(["-c", "not_a_guc=1"]).unwrap_err();
        assert!(
            error
                .message
                .contains("unrecognized configuration parameter")
        );
    }
}
