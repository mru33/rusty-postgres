//! The `pg_checksums` command-line entry point.
//!
//! Verifies, enables or disables data page checksums in a cluster.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use rusty_initdb::{ChecksumAction, ChecksumReport, run_checksums};

const HELP: &str = "\
pg_checksums verifies or changes data page checksums.

Usage:
  pg_checksums [OPTION]... -D DATADIR --check|--enable|--disable

Options:
  -D, --pgdata=DATADIR   location of the database storage area (required)
  -c, --check           verify checksums
  -e, --enable          compute checksums for pages that lack them
  -d, --disable         clear the checksum flag in pg_control
  -N, --no-sync         do not flush writes to disk
  -v, --verbose         report each relation file
  -h, --help            show this help, then exit
  -V, --version         output version information, then exit
";

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1)) {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "pg_checksums: error: {message}");
            ExitCode::FAILURE
        }
    }
}

struct Arguments {
    pgdata: Option<PathBuf>,
    action: Option<ChecksumAction>,
    no_sync: bool,
    verbose: bool,
    info: bool,
    help: bool,
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<ExitCode, String> {
    let arguments = parse(args)?;
    if arguments.help {
        print!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    if arguments.info {
        println!(
            "pg_checksums (Rusty PostgreSQL) {}",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(ExitCode::SUCCESS);
    }
    let pgdata = arguments
        .pgdata
        .ok_or_else(|| "no data directory specified; use -D or --pgdata".to_owned())?;
    let action = arguments
        .action
        .ok_or_else(|| "one of --check, --enable or --disable is required".to_owned())?;
    let mut out = std::io::stdout();
    let report = run_checksums(
        &pgdata,
        action,
        !arguments.no_sync,
        arguments.verbose,
        &mut out,
    )
    .map_err(|error| error.to_string())?;
    match action {
        ChecksumAction::Check => {
            report_bad_pages(&report);
            if report.is_clean() {
                println!(
                    "Checksums are correct: {} pages in {} files.",
                    report.pages, report.files
                );
                Ok(ExitCode::SUCCESS)
            } else {
                println!(
                    "Checksum verification failed: {} bad page(s).",
                    report.bad_pages.len()
                );
                Ok(ExitCode::FAILURE)
            }
        }
        ChecksumAction::Enable => {
            println!(
                "Data checksums successfully enabled: {} page(s) updated.",
                report.updated_pages
            );
            Ok(ExitCode::SUCCESS)
        }
        ChecksumAction::Disable => {
            println!("Data checksums successfully disabled.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn report_bad_pages(report: &ChecksumReport) {
    for page in &report.bad_pages {
        println!(
            "bad checksum in file \"{}\", block {}",
            page.path.display(),
            page.block
        );
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Arguments, String> {
    let args: Vec<OsString> = args.into_iter().collect();
    let mut pgdata = None;
    let mut action = None;
    let mut no_sync = false;
    let mut verbose = false;
    let mut info = false;
    let mut help = false;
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
            "-c" | "--check" => set_action(&mut action, ChecksumAction::Check)?,
            "-e" | "--enable" => set_action(&mut action, ChecksumAction::Enable)?,
            "-d" | "--disable" => set_action(&mut action, ChecksumAction::Disable)?,
            "-N" | "--no-sync" => no_sync = true,
            "-v" | "--verbose" => verbose = true,
            "-h" | "--help" | "-?" => help = true,
            "-V" | "--version" => info = true,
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
        action,
        no_sync,
        verbose,
        info,
        help,
    })
}

fn set_action(slot: &mut Option<ChecksumAction>, action: ChecksumAction) -> Result<(), String> {
    if slot.is_some() {
        return Err("only one of --check, --enable or --disable may be given".to_owned());
    }
    *slot = Some(action);
    Ok(())
}
