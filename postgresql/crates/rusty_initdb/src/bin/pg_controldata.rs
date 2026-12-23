//! The `pg_controldata` command-line entry point.
//!
//! Prints the control file fields of a data directory in PostgreSQL's text
//! layout. With `--check-upgrade` it instead reports whether the directory's
//! layout can be upgraded by this binary's `pg_upgrade`.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use rusty_initdb::{CLUSTER_LAYOUT_VERSION, ControlData, check_upgrade};

const HELP: &str = "\
pg_controldata shows the control information of a Rusty PostgreSQL cluster.

Usage:
  pg_controldata [OPTION]... [DATADIR]

Options:
  -D, --pgdata=DATADIR    location of the database storage area
      --check-upgrade    report whether DATADIR can be upgraded by this binary
  -h, --help             show this help, then exit
  -V, --version          output version information, then exit
";

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "pg_controldata: error: {message}");
            ExitCode::FAILURE
        }
    }
}

struct Arguments {
    pgdata: Option<PathBuf>,
    check_upgrade: bool,
    action: Action,
}

enum Action {
    Show,
    Help,
    Version,
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<(), String> {
    let arguments = parse(args)?;
    match arguments.action {
        Action::Help => {
            print!("{HELP}");
            Ok(())
        }
        Action::Version => {
            println!(
                "pg_controldata (Rusty PostgreSQL) {}",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
        Action::Show => {
            let pgdata = arguments
                .pgdata
                .ok_or_else(|| "no data directory specified; use -D or --pgdata".to_owned())?;
            if arguments.check_upgrade {
                let check = check_upgrade(&pgdata, CLUSTER_LAYOUT_VERSION)
                    .map_err(|error| error.to_string())?;
                println!("Data directory layout: {}", check.data_layout);
                println!("Target binary layout:  {}", check.target_layout);
                println!("pg_upgrade: {}", check.action.as_str());
            } else {
                let data = ControlData::read(&pgdata).map_err(|error| error.to_string())?;
                print!("{}", data.format());
            }
            Ok(())
        }
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Arguments, String> {
    let args: Vec<OsString> = args.into_iter().collect();
    let mut pgdata = None;
    let mut check_upgrade = false;
    let mut action = Action::Show;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index]
            .to_str()
            .ok_or_else(|| "arguments must be valid UTF-8".to_owned())?;
        match arg {
            "-D" | "--pgdata" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("option {arg} requires a value"))?;
                pgdata = Some(PathBuf::from(value));
            }
            "--check-upgrade" => check_upgrade = true,
            "-h" | "--help" | "-?" => action = Action::Help,
            "-V" | "--version" => action = Action::Version,
            other => {
                if let Some(value) = other.strip_prefix("--pgdata=") {
                    pgdata = Some(PathBuf::from(value));
                } else if other.starts_with('-') {
                    return Err(format!("unrecognized option \"{other}\""));
                } else if pgdata.is_none() {
                    pgdata = Some(PathBuf::from(other));
                } else {
                    return Err(format!("unexpected argument \"{other}\""));
                }
            }
        }
        index += 1;
    }
    Ok(Arguments {
        pgdata,
        check_upgrade,
        action,
    })
}
