//! `rusty_regress`: the differential regression harness binary.

use std::error::Error;
use std::process::ExitCode;
use std::time::Instant;

use rusty_testkit::cli::{self, Invocation, Mode};
use rusty_testkit::fuzz_driver::{self, FuzzConfig};
use rusty_testkit::isolation_runner::{self, IsolationReport};
use rusty_testkit::pg_regress;
use rusty_testkit::report::{self, BaselineDelta, RunReport};
use rusty_testkit::runner::{self, Report};
use rusty_testkit::shard;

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

enum Outcome {
    Runner(Report),
    Isolation(IsolationReport),
}

fn run() -> Result<bool, Box<dyn Error>> {
    match cli::parse(std::env::args().skip(1))? {
        Invocation::Help => {
            print!("{}", cli::usage());
            Ok(true)
        }
        Invocation::Run(cli) => {
            let started = Instant::now();
            let outcome = match cli.mode {
                Mode::Aggregate => {
                    let directory = cli
                        .aggregate_shards
                        .as_ref()
                        .ok_or("--aggregate-shards is required")?;
                    let reports = shard::read_shard_reports(directory)?;
                    let merged = shard::aggregate_shards(&reports);
                    match cli.report_format() {
                        Some(format) => {
                            let rendered = merged.render(format);
                            match &cli.report_file {
                                Some(path) => report::write_report(path, &rendered)?,
                                None => print!("{rendered}"),
                            }
                        }
                        None => print!("{}", merged.to_text()),
                    }
                    if let Some(baseline_path) = &cli.compare_baseline {
                        let text = std::fs::read_to_string(baseline_path)?;
                        let baseline = report::parse_baseline(&text)?;
                        let delta = BaselineDelta::compute(&merged, &baseline);
                        print!("{}", delta.render_text());
                    }
                    return Ok(merged.summary.passed == merged.summary.total);
                }
                Mode::Isolation => {
                    Outcome::Isolation(isolation_runner::run_isolation(&cli.isolation_config()?)?)
                }
                Mode::Regression => Outcome::Runner(runner::run_regression(&cli.runner_config()?)?),
                Mode::Capture => Outcome::Runner(runner::capture(&cli.runner_config()?)?),
                Mode::Differential => {
                    Outcome::Runner(runner::run_differential(&cli.differential_config()?)?)
                }
                Mode::Schedule => {
                    Outcome::Runner(pg_regress::run_schedule(&cli.schedule_config()?)?)
                }
            };
            let success = match &outcome {
                Outcome::Runner(report) => report.success(),
                Outcome::Isolation(report) => report.success(),
            };
            let mut run_report = match &outcome {
                Outcome::Runner(report) => {
                    RunReport::from_runner(cli.mode.label(), &cli.command_label(), report)
                }
                Outcome::Isolation(report) => {
                    RunReport::from_isolation(&cli.command_label(), report)
                }
            };
            run_report.summary.total_duration = started.elapsed();

            match cli.report_format() {
                Some(format) => {
                    let rendered = run_report.render(format);
                    match &cli.report_file {
                        Some(path) => report::write_report(path, &rendered)?,
                        None => print!("{rendered}"),
                    }
                }
                None => match &outcome {
                    Outcome::Runner(report) => report.print(),
                    Outcome::Isolation(report) => report.print(),
                },
            }

            if let Some(baseline_path) = &cli.compare_baseline {
                let text = std::fs::read_to_string(baseline_path)?;
                let baseline = report::parse_baseline(&text)?;
                let delta = BaselineDelta::compute(&run_report, &baseline);
                print!("{}", delta.render_text());
            }
            Ok(success)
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
