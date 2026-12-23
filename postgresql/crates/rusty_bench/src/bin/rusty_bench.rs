//! The `rusty_bench` command-line entry point.

use std::process::ExitCode;

use rusty_bench::BenchError;
use rusty_bench::analytical::{self, AnalyticalReport};
use rusty_bench::cli::{self, Command, Invocation, OutputFormat, Parsed};
use rusty_bench::compare;
use rusty_bench::generate;
use rusty_bench::queries::{TpchParams, validate_with_rusty_sql};
use rusty_bench::query_runner::{self, QueryRunConfig};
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
        Command::Queries(config) => {
            if config.validate {
                let report = validate_with_rusty_sql();
                if !report.is_valid() {
                    return Err(BenchError::Config(report.errors.join("; ")));
                }
                println!(
                    "validated {} TPC-H templates and {} ClickBench queries",
                    report.tpch, report.clickbench
                );
            } else {
                let dsn = config
                    .dsn
                    .ok_or_else(|| BenchError::Config("queries requires --dsn".to_owned()))?;
                let (set, queries) = match config.set {
                    cli::QuerySetKind::Tpch => (
                        "tpch",
                        query_runner::tpch_named_queries(&TpchParams::default())?,
                    ),
                    cli::QuerySetKind::ClickBench => {
                        ("clickbench", query_runner::clickbench_named_queries())
                    }
                };
                let run_config = QueryRunConfig {
                    set: set.to_owned(),
                    dsn,
                    compare: config.compare,
                    queries,
                    timeout: config.timeout,
                };
                let report = query_runner::run_query_set(&run_config)?;
                match output {
                    OutputFormat::Json => println!("{}", report.render_json()),
                    OutputFormat::Table => print!("{}", report.render_table()),
                    OutputFormat::Csv => print!("{}", report.render_csv()),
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
