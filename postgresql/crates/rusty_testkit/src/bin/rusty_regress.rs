//! `rusty_regress`: the differential regression harness binary.

use std::error::Error;
use std::process::ExitCode;

use rusty_testkit::cli::{self, Invocation, Mode};
use rusty_testkit::fuzz_driver::{self, FuzzConfig};
use rusty_testkit::isolation_runner;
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
            if cli.mode == Mode::Isolation {
                let report = isolation_runner::run_isolation(&cli.isolation_config()?)?;
                report.print();
                return Ok(report.success());
            }
            let report: Report = match cli.mode {
                Mode::Regression => runner::run_regression(&cli.runner_config()?)?,
                Mode::Capture => runner::capture(&cli.runner_config()?)?,
                Mode::Differential => runner::run_differential(&cli.differential_config()?)?,
                Mode::Schedule => pg_regress::run_schedule(&cli.schedule_config()?)?,
                Mode::Isolation => {
                    return Err("isolation runs are handled above".into());
                }
            };
            report.print();
            Ok(report.success())
        }
        Invocation::Fuzz(options) => {
            let mut config = FuzzConfig::new(
                options.seed,
                options.iterations,
                options.reference.clone(),
                options.candidate.clone(),
            );
            config.schema = options.schema.clone();
            config.keep_going = options.keep_going;
            let report = fuzz_driver::run_fuzz(&config)?;
            print!("{}", report.render());
            Ok(report.success())
        }
        Invocation::Replay(options) => {
            let report = fuzz_driver::replay(&options.file)?;
            print!("{}", report.render());
            Ok(!report.diverged())
        }
    }
}
