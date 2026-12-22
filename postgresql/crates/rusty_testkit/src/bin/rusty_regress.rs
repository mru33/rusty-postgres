//! `rusty_regress`: the differential regression harness binary.

use std::error::Error;
use std::process::ExitCode;

use rusty_testkit::cli::{self, Invocation, Mode};
use rusty_testkit::pg_regress;
use rusty_testkit::runner::{self, Report};

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("rusty_regress: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<bool, Box<dyn Error>> {
    match cli::parse(std::env::args().skip(1))? {
        Invocation::Help => {
            print!("{}", cli::usage());
            Ok(true)
        }
        Invocation::Run(cli) => {
            let report: Report = match cli.mode {
                Mode::Regression => runner::run_regression(&cli.runner_config()?)?,
                Mode::Capture => runner::capture(&cli.runner_config()?)?,
                Mode::Differential => runner::run_differential(&cli.differential_config()?)?,
                Mode::Schedule => pg_regress::run_schedule(&cli.schedule_config()?)?,
            };
            report.print();
            Ok(report.success())
        }
    }
}
