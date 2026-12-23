//! The `rusty_bench` command-line entry point.

use std::process::ExitCode;

use rusty_bench::BenchError;
use rusty_bench::analytical::{self, AnalyticalReport};
use rusty_bench::cli::{self, Command, Invocation, OutputFormat, Parsed};
use rusty_bench::compare;
use rusty_bench::generate;
use rusty_bench::runner;
use rusty_bench::selfbench;
use rusty_bench::storage;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rusty_bench: {error}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: Vec<String>) -> Result<(), BenchError> {
    match cli::parse_args(args)? {
        Parsed::Help(text) => {
            print!("{text}");
            Ok(())
        }
        Parsed::Invocation(invocation) => execute(*invocation),
    }
}

fn execute(invocation: Invocation) -> Result<(), BenchError> {
    let Invocation { command, output } = invocation;
    match command {
        Command::Run(config) => {
            let report = runner::run(&config)?;
            match output {
                OutputFormat::Json => println!("{}", report.render_json()),
                OutputFormat::Table => print!("{}", report.render_table()),
                OutputFormat::Csv => {
                    return Err(BenchError::Config(
                        "--csv is only supported for clickbench and tpch query results".to_owned(),
                    ));
                }
            }
        }
        Command::Clickbench(config) => {
            render_analytical(analytical::run_clickbench(&config)?, output)?;
        }
        Command::Tpch(config) => {
            render_analytical(analytical::run_tpch(&config)?, output)?;
        }
        Command::Size(config) => {
            let report = storage::run_size(&config)?;
            match output {
                OutputFormat::Json => println!("{}", report.render_json()),
                OutputFormat::Table => print!("{}", report.render_table()),
                OutputFormat::Csv => {
                    return Err(BenchError::Config(
                        "--csv is only supported for clickbench and tpch query results".to_owned(),
                    ));
                }
            }
        }
        Command::Generate(config) => {
            let report = generate::run_generate(&config)?;
            match output {
                OutputFormat::Json => println!("{}", report.render_json()),
                OutputFormat::Table => print!("{}", report.render_table()),
                OutputFormat::Csv => {
                    return Err(BenchError::Config(
                        "--csv is only supported for clickbench and tpch query results".to_owned(),
                    ));
                }
            }
        }
        Command::Compare(config) => {
            let report = compare::run_compare(&config)?;
            match output {
                OutputFormat::Json => println!("{}", report.render_json()),
                OutputFormat::Table => print!("{}", report.render_table()),
                OutputFormat::Csv => {
                    return Err(BenchError::Config(
                        "--csv is only supported for clickbench and tpch query results".to_owned(),
                    ));
                }
            }
        }
        Command::Selfbench(config) => {
            let report = selfbench::run_selfbench(&config)?;
            match output {
                OutputFormat::Json => println!("{}", report.render_json()),
                OutputFormat::Table => print!("{}", report.render_table()),
                OutputFormat::Csv => {
                    return Err(BenchError::Config(
                        "--csv is only supported for clickbench and tpch query results".to_owned(),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn render_analytical(report: AnalyticalReport, output: OutputFormat) -> Result<(), BenchError> {
    match output {
        OutputFormat::Json => println!("{}", report.render_json()),
        OutputFormat::Table => print!("{}", report.render_table()),
        OutputFormat::Csv => print!("{}", report.render_csv()),
    }
    Ok(())
}
