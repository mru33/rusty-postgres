//! Minimal `rusty_waldump` command-line front end.

use std::env;
use std::path::Path;
use std::process::ExitCode;

use rusty_wal::waldump::waldump_decoded;
use rusty_wal::{DEFAULT_SEGMENT_SIZE, Lsn, TimelineId};

fn parse_lsn(text: &str) -> Option<Lsn> {
    if let Some((high, low)) = text.split_once('/') {
        let high = u64::from_str_radix(high, 16).ok()?;
        let low = u64::from_str_radix(low, 16).ok()?;
        Some(Lsn::new((high << 32) | low))
    } else {
        text.parse::<u64>().ok().map(Lsn::new)
    }
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(dir) = args.next() else {
        eprintln!("usage: rusty_waldump <wal-dir> [start-lsn] [end-lsn]");
        return ExitCode::FAILURE;
    };
    let start = match args.next() {
        Some(text) => match parse_lsn(&text) {
            Some(lsn) => lsn,
            None => {
                eprintln!("invalid start LSN: {text}");
                return ExitCode::FAILURE;
            }
        },
        None => Lsn::ZERO,
    };
    let end = match args.next() {
        Some(text) => match parse_lsn(&text) {
            Some(lsn) => lsn,
            None => {
                eprintln!("invalid end LSN: {text}");
                return ExitCode::FAILURE;
            }
        },
        None => Lsn::new(u64::MAX),
    };
    if args.next().is_some() {
        eprintln!("usage: rusty_waldump <wal-dir> [start-lsn] [end-lsn]");
        return ExitCode::FAILURE;
    }
    match waldump_decoded(
        Path::new(&dir),
        TimelineId::FIRST,
        DEFAULT_SEGMENT_SIZE,
        start,
        end,
    ) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("rusty_waldump: {err}");
            ExitCode::FAILURE
        }
    }
}
