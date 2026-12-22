//! Command-line parsing.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use crate::BenchError;
use crate::analytical::AnalyticalConfig;
use crate::dsn::Dsn;
use crate::runner::{RunConfig, WorkloadSource};
use crate::storage::SizeConfig;
use crate::workload::BuiltinKind;

/// The selected output format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    /// Aligned human-readable tables.
    #[default]
    Table,
    /// Machine-readable JSON.
    Json,
    /// Per-query CSV.
    Csv,
}

/// A parsed command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `run`: execute a workload.
    Run(RunConfig),
    /// `clickbench`: load a TSV and run query files.
    Clickbench(AnalyticalConfig),
    /// `tpch`: load `.tbl` files and run query files.
    Tpch(AnalyticalConfig),
    /// `size`: measure storage.
    Size(SizeConfig),
}

/// A fully parsed invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    /// The command to execute.
    pub command: Command,
    /// How to render the result.
    pub output: OutputFormat,
}

/// The result of parsing the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// Help or version text was requested.
    Help(String),
    /// Work to execute.
    Invocation(Box<Invocation>),
}

/// Parses command-line arguments (without the program name).
pub fn parse_args<I>(args: I) -> Result<Parsed, BenchError>
where
    I: IntoIterator<Item = String>,
{
    let items: Vec<String> = args.into_iter().collect();
    let Some(first) = items.first() else {
        return Err(BenchError::Config(
            "no command given; try --help".to_owned(),
        ));
    };
    match first.as_str() {
        "--help" | "-h" | "help" => return Ok(Parsed::Help(help_text())),
        "--version" | "-V" => {
            return Ok(Parsed::Help(format!(
                "rusty_bench {}\n",
                env!("CARGO_PKG_VERSION")
            )));
        }
        _ => {}
    }

    let mut output = OutputFormat::Table;
    let mut filtered = Vec::new();
    for item in items {
        match item.as_str() {
            "--json" => {
                if output == OutputFormat::Csv {
                    return Err(BenchError::Config(
                        "choose either --json or --csv".to_owned(),
                    ));
                }
                output = OutputFormat::Json;
            }
            "--csv" => {
                if output == OutputFormat::Json {
                    return Err(BenchError::Config(
                        "choose either --json or --csv".to_owned(),
                    ));
                }
                output = OutputFormat::Csv;
            }
            _ => filtered.push(item),
        }
    }

    let command_name = filtered
        .first()
        .cloned()
        .ok_or_else(|| BenchError::Config("no command given; try --help".to_owned()))?;
    let rest = &filtered[1..];
    let command = match command_name.as_str() {
        "run" => Command::Run(parse_run(rest)?),
        "clickbench" => Command::Clickbench(parse_analytical(rest, "clickbench")?),
        "tpch" => Command::Tpch(parse_analytical(rest, "tpch")?),
        "size" => Command::Size(parse_size(rest)?),
        other => {
            return Err(BenchError::Config(format!(
                "unknown command {other:?}; expected run, clickbench, tpch or size"
            )));
        }
    };

    if output == OutputFormat::Csv && !matches!(command, Command::Clickbench(_) | Command::Tpch(_))
    {
        return Err(BenchError::Config(
            "--csv is only supported for clickbench and tpch query results".to_owned(),
        ));
    }

    Ok(Parsed::Invocation(Box::new(Invocation { command, output })))
}

fn parse_run(items: &[String]) -> Result<RunConfig, BenchError> {
    let mut args = Args::new(items);
    let mut dsn = None;
    let mut script = None;
    let mut builtin = None;
    let mut clients = 1usize;
    let mut duration = None;
    let mut transactions = None;
    let mut scale = 1u32;
    let mut seed = 1u64;
    let mut initialize = false;

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--dsn" => dsn = Some(Dsn::parse(&args.value(inline, "--dsn")?)?),
            "--script" => script = Some(PathBuf::from(args.value(inline, "--script")?)),
            "--builtin" => {
                let value = args.value(inline, "--builtin")?;
                builtin = Some(BuiltinKind::parse(&value).ok_or_else(|| {
                    BenchError::Config(format!(
                        "unknown built-in workload {value:?}; expected tpcb, oltp or scan"
                    ))
                })?);
            }
            "--clients" => {
                clients = parse_number(&args.value(inline, "--clients")?, "--clients")?;
            }
            "--duration" => {
                let seconds: u64 = parse_number(&args.value(inline, "--duration")?, "--duration")?;
                duration = Some(Duration::from_secs(seconds));
            }
            "--transactions" => {
                transactions = Some(parse_number(
                    &args.value(inline, "--transactions")?,
                    "--transactions",
                )?);
            }
            "--scale" => scale = parse_number(&args.value(inline, "--scale")?, "--scale")?,
            "--seed" => seed = parse_number(&args.value(inline, "--seed")?, "--seed")?,
            "--initialize" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--initialize does not take a value".to_owned(),
                    ));
                }
                initialize = true;
            }
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for run"
                )));
            }
        }
    }

    let dsn = dsn.ok_or_else(|| BenchError::Config("run requires --dsn".to_owned()))?;
    let workload = match (script, builtin) {
        (Some(_), Some(_)) => {
            return Err(BenchError::Config(
                "choose either --script or --builtin, not both".to_owned(),
            ));
        }
        (Some(script), None) => WorkloadSource::Script(script),
        (None, Some(builtin)) => WorkloadSource::Builtin(builtin),
        (None, None) => {
            return Err(BenchError::Config(
                "run requires --script or --builtin".to_owned(),
            ));
        }
    };

    let config = RunConfig {
        dsn,
        workload,
        clients,
        duration,
        transactions,
        scale,
        seed,
        initialize,
    };
    config.validate()?;
    Ok(config)
}

fn parse_analytical(items: &[String], suite: &str) -> Result<AnalyticalConfig, BenchError> {
    let mut args = Args::new(items);
    let mut dsn = None;
    let mut data = None;
    let mut table = None;
    let mut schema = None;
    let mut queries = None;

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--dsn" => dsn = Some(Dsn::parse(&args.value(inline, "--dsn")?)?),
            "--tsv" if suite == "clickbench" => {
                data = Some(PathBuf::from(args.value(inline, "--tsv")?));
            }
            "--data-dir" if suite == "tpch" => {
                data = Some(PathBuf::from(args.value(inline, "--data-dir")?));
            }
            "--table" if suite == "clickbench" => {
                table = Some(args.value(inline, "--table")?);
            }
            "--schema" => schema = Some(PathBuf::from(args.value(inline, "--schema")?)),
            "--queries" => queries = Some(PathBuf::from(args.value(inline, "--queries")?)),
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for {suite}"
                )));
            }
        }
    }

    let dsn = dsn.ok_or_else(|| BenchError::Config(format!("{suite} requires --dsn")))?;
    let data = data.ok_or_else(|| {
        BenchError::Config(format!(
            "{suite} requires {}",
            if suite == "clickbench" {
                "--tsv"
            } else {
                "--data-dir"
            }
        ))
    })?;
    let queries =
        queries.ok_or_else(|| BenchError::Config(format!("{suite} requires --queries")))?;
    Ok(AnalyticalConfig {
        dsn,
        data,
        table,
        schema,
        queries,
    })
}

fn parse_size(items: &[String]) -> Result<SizeConfig, BenchError> {
    let mut args = Args::new(items);
    let mut dsn = None;
    let mut compare = None;
    let mut databases = Vec::new();
    let mut tables = Vec::new();

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--dsn" => dsn = Some(Dsn::parse(&args.value(inline, "--dsn")?)?),
            "--compare" => compare = Some(Dsn::parse(&args.value(inline, "--compare")?)?),
            "--database" => databases.push(args.value(inline, "--database")?),
            "--table" => tables.push(args.value(inline, "--table")?),
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for size"
                )));
            }
        }
    }

    let dsn = dsn.ok_or_else(|| BenchError::Config("size requires --dsn".to_owned()))?;
    Ok(SizeConfig {
        dsn,
        compare,
        databases,
        tables,
    })
}

fn parse_number<T>(value: &str, flag: &str) -> Result<T, BenchError>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|error| BenchError::Config(format!("invalid value for {flag}: {error}")))
}

struct Args<'a> {
    items: &'a [String],
    index: usize,
}

impl<'a> Args<'a> {
    fn new(items: &'a [String]) -> Self {
        Self { items, index: 0 }
    }

    /// Returns the next flag, splitting `--name=value`.
    fn next_flag(&mut self) -> Option<(String, Option<String>)> {
        let token = self.items.get(self.index)?.clone();
        self.index += 1;
        if let Some(rest) = token.strip_prefix("--") {
            if let Some((name, value)) = rest.split_once('=') {
                return Some((format!("--{name}"), Some(value.to_owned())));
            }
        }
        Some((token, None))
    }

    fn value(&mut self, inline: Option<String>, flag: &str) -> Result<String, BenchError> {
        if let Some(value) = inline {
            return Ok(value);
        }
        let value = self
            .items
            .get(self.index)
            .cloned()
            .ok_or_else(|| BenchError::Config(format!("{flag} requires a value")))?;
        self.index += 1;
        Ok(value)
    }
}

/// The `--help` text.
pub fn help_text() -> String {
    "\
rusty_bench - benchmark and storage-size harness for Rusty PostgreSQL

USAGE:
    rusty_bench [--json | --csv] <command> [options]

COMMANDS:
    run         Run a SQL script or a built-in workload
    clickbench  Load a local TSV and run query files
    tpch        Load local TPC-H .tbl files and run query files
    size        Measure database, table and index sizes

RUN:
    --dsn DSN               Connection string (required)
    --script FILE           SQL script to run
    --builtin NAME          tpcb, oltp or scan
    --clients N             Client threads / connections (default 1)
    --duration SECONDS      Run for a wall-clock duration
    --transactions N        Run N transactions in total
    --scale N               Built-in workload scale (default 1)
    --seed N                Deterministic workload seed (default 1)
    --initialize            Create and seed the built-in schema first
    Use exactly one of --script or --builtin and one of --duration or
    --transactions.

CLICKBENCH:
    --dsn DSN               Connection string (required)
    --tsv FILE              Local TSV file (required)
    --table NAME            Table name (default hits)
    --schema FILE           Optional schema SQL file
    --queries FILE|DIR      Query file or directory (required)

TPCH:
    --dsn DSN               Connection string (required)
    --data-dir DIR          Directory of .tbl files (required)
    --schema FILE           Optional schema SQL file
    --queries FILE|DIR      Query file or directory (required)

SIZE:
    --dsn DSN               Connection string (required)
    --compare DSN           Also measure a second server and print ratios
    --database NAME         Database to measure (repeatable)
    --table NAME            Table to measure (repeatable)

OUTPUT:
    --json                  Machine-readable JSON
    --csv                   Per-query CSV (clickbench and tpch only)
"
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(input: &[&str]) -> Vec<String> {
        input.iter().map(|value| (*value).to_owned()).collect()
    }

    fn invocation(input: &[&str]) -> Invocation {
        match parse_args(args(input)).unwrap() {
            Parsed::Invocation(invocation) => *invocation,
            Parsed::Help(text) => panic!("unexpected help: {text}"),
        }
    }

    #[test]
    fn parses_help_and_version() {
        assert!(matches!(
            parse_args(args(&["--help"])).unwrap(),
            Parsed::Help(text) if text.contains("USAGE")
        ));
        assert!(matches!(
            parse_args(args(&["--version"])).unwrap(),
            Parsed::Help(text) if text.contains("rusty_bench")
        ));
        assert!(parse_args(args(&[])).is_err());
    }

    #[test]
    fn parses_run_with_script() {
        let invocation = invocation(&[
            "run",
            "--dsn",
            "postgres://alice:secret@localhost/app",
            "--script",
            "workload.sql",
            "--clients",
            "4",
            "--duration",
            "10",
            "--scale=2",
            "--seed",
            "7",
        ]);
        let Command::Run(config) = invocation.command else {
            panic!("expected run");
        };
        assert_eq!(config.clients, 4);
        assert_eq!(config.duration, Some(Duration::from_secs(10)));
        assert_eq!(config.transactions, None);
        assert_eq!(config.scale, 2);
        assert_eq!(config.seed, 7);
        assert_eq!(
            config.workload,
            WorkloadSource::Script(PathBuf::from("workload.sql"))
        );
        assert_eq!(invocation.output, OutputFormat::Table);
    }

    #[test]
    fn parses_run_with_builtin() {
        let invocation = invocation(&[
            "run",
            "--dsn=postgres://localhost/app",
            "--builtin",
            "tpcb",
            "--transactions",
            "1000",
            "--initialize",
        ]);
        let Command::Run(config) = invocation.command else {
            panic!("expected run");
        };
        assert_eq!(config.workload, WorkloadSource::Builtin(BuiltinKind::Tpcb));
        assert_eq!(config.transactions, Some(1000));
        assert!(config.initialize);
    }

    #[test]
    fn run_rejects_bad_combinations() {
        let base = ["run", "--dsn", "postgres://localhost/app"];
        assert!(parse_args(args(&[base.as_slice(), &["--builtin", "tpcb"]].concat())).is_err());
        assert!(
            parse_args(args(
                &[
                    base.as_slice(),
                    &["--script", "x.sql", "--builtin", "tpcb", "--duration", "1"]
                ]
                .concat()
            ))
            .is_err()
        );
        assert!(
            parse_args(args(
                &[
                    base.as_slice(),
                    &[
                        "--script",
                        "x.sql",
                        "--duration",
                        "1",
                        "--transactions",
                        "2"
                    ]
                ]
                .concat()
            ))
            .is_err()
        );
        assert!(
            parse_args(args(
                &[
                    base.as_slice(),
                    &["--script", "x.sql", "--duration", "1", "--nope"]
                ]
                .concat()
            ))
            .is_err()
        );
        assert!(
            parse_args(args(
                &[
                    base.as_slice(),
                    &["--script", "x.sql", "--duration", "1", "--builtin"]
                ]
                .concat()
            ))
            .is_err()
        );
    }

    #[test]
    fn run_requires_dsn() {
        assert!(parse_args(args(&["run", "--builtin", "scan", "--duration", "1"])).is_err());
    }

    #[test]
    fn parses_clickbench() {
        let invocation = invocation(&[
            "clickbench",
            "--dsn",
            "postgres://localhost/app",
            "--tsv",
            "hits.tsv",
            "--table",
            "hits",
            "--schema",
            "schema.sql",
            "--queries",
            "queries",
        ]);
        let Command::Clickbench(config) = invocation.command else {
            panic!("expected clickbench");
        };
        assert_eq!(config.data, PathBuf::from("hits.tsv"));
        assert_eq!(config.table.as_deref(), Some("hits"));
        assert_eq!(config.schema, Some(PathBuf::from("schema.sql")));
        assert_eq!(config.queries, PathBuf::from("queries"));
    }

    #[test]
    fn parses_tpch() {
        let invocation = invocation(&[
            "tpch",
            "--dsn",
            "postgres://localhost/app",
            "--data-dir",
            "data",
            "--queries",
            "queries",
        ]);
        let Command::Tpch(config) = invocation.command else {
            panic!("expected tpch");
        };
        assert_eq!(config.data, PathBuf::from("data"));
        assert!(config.table.is_none());
    }

    #[test]
    fn analytical_requires_data_and_queries() {
        assert!(parse_args(args(&["clickbench", "--dsn", "postgres://localhost/app"])).is_err());
        assert!(
            parse_args(args(&[
                "clickbench",
                "--dsn",
                "postgres://localhost/app",
                "--tsv",
                "hits.tsv"
            ]))
            .is_err()
        );
        assert!(
            parse_args(args(&[
                "tpch",
                "--dsn",
                "postgres://localhost/app",
                "--data-dir",
                "data",
                "--table",
                "x",
                "--queries",
                "q"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_size_with_repeats_and_compare() {
        let invocation = invocation(&[
            "size",
            "--dsn",
            "postgres://localhost/app",
            "--compare",
            "postgres://localhost:5433/app",
            "--database",
            "app",
            "--database=other",
            "--table",
            "public.t",
        ]);
        let Command::Size(config) = invocation.command else {
            panic!("expected size");
        };
        assert_eq!(config.databases, ["app", "other"]);
        assert_eq!(config.tables, ["public.t"]);
        assert!(config.compare.is_some());
    }

    #[test]
    fn global_output_flags_can_precede_the_command() {
        let first = invocation(&[
            "--json",
            "size",
            "--dsn",
            "postgres://localhost/app",
            "--table",
            "t",
        ]);
        assert_eq!(first.output, OutputFormat::Json);

        let second = invocation(&[
            "tpch",
            "--csv",
            "--dsn",
            "postgres://localhost/app",
            "--data-dir",
            "data",
            "--queries",
            "q",
        ]);
        assert_eq!(second.output, OutputFormat::Csv);
    }

    #[test]
    fn output_flags_are_validated() {
        assert!(
            parse_args(args(&[
                "--json",
                "--csv",
                "size",
                "--dsn",
                "postgres://localhost/app"
            ]))
            .is_err()
        );
        assert!(
            parse_args(args(&[
                "--csv",
                "run",
                "--dsn",
                "postgres://localhost/app",
                "--builtin",
                "scan",
                "--duration",
                "1"
            ]))
            .is_err()
        );
    }

    #[test]
    fn rejects_unknown_command() {
        assert!(parse_args(args(&["frobnicate"])).is_err());
    }
}
