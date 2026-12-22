//! The `initdb` command-line entry point.

#![forbid(unsafe_code)]

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    if let Err(error) = rusty_initdb::check_running_user() {
        let _ = writeln!(std::io::stderr(), "initdb: error: {error}");
        return ExitCode::FAILURE;
    }
    let mut input = std::io::stdin().lock();
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    match rusty_initdb::run(std::env::args_os().skip(1), &mut input, &mut out, &mut err) {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(err, "initdb: error: {error}");
            ExitCode::FAILURE
        }
    }
}
