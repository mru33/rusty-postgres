//! The `pg_resetwal` command-line entry point.
//!
//! Rewrites the control file, WAL directory and catalog header of a cluster
//! that cannot be started normally.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rusty_initdb::{ControlData, ResetOptions, reset_wal};

const HELP: &str = "\
pg_resetwal resets the WAL and control information of a cluster.

Usage:
  pg_resetwal [OPTION]... -D DATADIR

Options:
  -D, --pgdata=DATADIR        location of the database storage area (required)
  -f, --force                proceed even if pg_control looks corrupt
  -x, --next-transaction-id=N next transaction id
  -o, --next-oid=N           next OID
  -l, --next-wal-file=WALFILE first WAL segment after the reset
  -n, --no-rename            keep existing WAL files
  -e, --end-of-wal           checkpoint at the end of the last WAL segment
  -m, --minimal              reset the catalog generation and applied LSN
  -h, --help                 show this help, then exit
  -V, --version              output version information, then exit
";

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "pg_resetwal: error: {message}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Arguments {
    pgdata: Option<PathBuf>,
    options: ResetOptions,
    info: bool,
    help: bool,
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<(), String> {
    let arguments = parse(args)?;
    if arguments.help {
        print!("{HELP}");
        return Ok(());
    }
    if arguments.info {
        println!(
            "pg_resetwal (Rusty PostgreSQL) {}",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }
    let pgdata = arguments
        .pgdata
        .ok_or_else(|| "no data directory specified; use -D or --pgdata".to_owned())?;
    let outcome = reset_wal(&pgdata, &arguments.options).map_err(|error| error.to_string())?;
    print_control(&pgdata, &outcome.control);
    println!("{:<38}{}", "Next transaction ID:", outcome.next_xid);
    println!("{:<38}{}", "Next OID:", outcome.next_oid);
    println!("{:<38}{}", "First WAL segment:", outcome.wal_segment);
    Ok(())
}

fn print_control(pgdata: &Path, control: &rusty_wal::ControlFile) {
    match ControlData::read(pgdata) {
        Ok(data) => print!("{}", data.format()),
        Err(_) => {
            println!(
                "{:<38}{}",
                "Database system identifier:", control.system_identifier
            );
            println!("{:<38}shut down", "Database cluster state:");
            println!(
                "{:<38}{}",
                "Latest checkpoint location:", control.checkpoint_lsn
            );
            println!(
                "{:<38}{}",
                "Latest checkpoint's REDO location:", control.redo_lsn
            );
            println!(
                "{:<38}{}",
                "Latest checkpoint's TimeLineID:",
                control.timeline.as_u32()
            );
            println!(
                "{:<38}{}",
                "Bytes per WAL segment:", control.wal_segment_size
            );
        }
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Arguments, String> {
    let args: Vec<OsString> = args.into_iter().collect();
    let mut parsed = Arguments::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index]
            .to_str()
            .ok_or_else(|| "arguments must be valid UTF-8".to_owned())?;
        match arg {
            "-D" | "--pgdata" => {
                parsed.pgdata = Some(PathBuf::from(next(&args, &mut index, arg)?));
            }
            "-f" | "--force" => parsed.options.force = true,
            "-n" | "--no-rename" => parsed.options.no_rename = true,
            "-e" | "--end-of-wal" => parsed.options.end_of_wal = true,
            "-m" | "--minimal" => parsed.options.minimal = true,
            "-x" | "--next-transaction-id" => {
                let value = next(&args, &mut index, arg)?;
                parsed.options.next_xid = Some(parse_u32(&value, arg)?);
            }
            "-o" | "--next-oid" => {
                let value = next(&args, &mut index, arg)?;
                parsed.options.next_oid = Some(parse_u32(&value, arg)?);
            }
            "-l" | "--next-wal-file" => {
                let value = next(&args, &mut index, arg)?;
                parsed.options.next_wal_file = Some(value);
            }
            "-h" | "--help" | "-?" => parsed.help = true,
            "-V" | "--version" => parsed.info = true,
            other => {
                if let Some(value) = other.strip_prefix("--pgdata=") {
                    parsed.pgdata = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--next-transaction-id=") {
                    parsed.options.next_xid = Some(parse_u32(value, "--next-transaction-id")?);
                } else if let Some(value) = other.strip_prefix("--next-oid=") {
                    parsed.options.next_oid = Some(parse_u32(value, "--next-oid")?);
                } else if let Some(value) = other.strip_prefix("--next-wal-file=") {
                    parsed.options.next_wal_file = Some(value.to_owned());
                } else if other.starts_with('-') {
                    return Err(format!("unrecognized option \"{other}\""));
                } else if parsed.pgdata.is_none() {
                    parsed.pgdata = Some(PathBuf::from(other));
                } else {
                    return Err(format!("unexpected argument \"{other}\""));
                }
            }
        }
        index += 1;
    }
    Ok(parsed)
}

fn next(args: &[OsString], index: &mut usize, option: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .ok_or_else(|| format!("option {option} requires a value"))?
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("the value of {option} must be valid UTF-8"))
}

fn parse_u32(value: &str, option: &str) -> Result<u32, String> {
    value
        .parse()
        .map_err(|_| format!("{option} expects an unsigned 32-bit number, got \"{value}\""))
}
