//! Command-line parsing.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use crate::BenchError;
use crate::analytical::AnalyticalConfig;
use crate::compare::CompareConfig;
use crate::dsn::Dsn;
use crate::generate::{GenerateConfig, GenerateFormat, Skew};
use crate::runner::{RunConfig, WorkloadSource};
use crate::selfbench::{SelfbenchConfig, parse_access_methods, parse_clients};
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

/// The embedded query set selected by `queries --set`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuerySetKind {
    /// The 22 TPC-H templates.
    Tpch,
    /// The 43 ClickBench queries.
    ClickBench,
}

impl QuerySetKind {
    /// Parses `tpch` or `clickbench`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "tpch" => Some(Self::Tpch),
            "clickbench" | "click" | "hits" => Some(Self::ClickBench),
            _ => None,
        }
    }

    /// The canonical name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tpch => "tpch",
            Self::ClickBench => "clickbench",
        }
    }
}

/// Configuration for the `queries` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueriesConfig {
    /// Embedded query set.
    pub set: QuerySetKind,
    /// Primary server, required unless validating.
    pub dsn: Option<Dsn>,
    /// Optional second server for comparison.
    pub compare: Option<Dsn>,
    /// Validate the templates instead of running them.
    pub validate: bool,
    /// Per-query timeout.
    pub timeout: Duration,
}

/// A parsed command.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// `run`: execute a workload.
    Run(RunConfig),
    /// `clickbench`: load a TSV and run query files.
    Clickbench(AnalyticalConfig),
    /// `tpch`: load `.tbl` files and run query files.
    Tpch(AnalyticalConfig),
    /// `size`: measure storage.
    Size(SizeConfig),
    /// `generate`: write benchmark data.
    Generate(GenerateConfig),
    /// `compare`: diff two JSON result files.
    Compare(CompareConfig),
    /// `selfbench`: start a server and benchmark it.
    Selfbench(SelfbenchConfig),
    /// `queries`: run or validate an embedded analytical query set.
    Queries(QueriesConfig),
}

/// A fully parsed invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct Invocation {
    /// The command to execute.
    pub command: Command,
    /// How to render the result.
    pub output: OutputFormat,
}

/// The result of parsing the command line.
#[derive(Clone, Debug, PartialEq)]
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
        "generate" => Command::Generate(parse_generate(rest)?),
        "compare" => Command::Compare(parse_compare(rest)?),
        "selfbench" => Command::Selfbench(parse_selfbench(rest)?),
        "queries" => Command::Queries(parse_queries(rest)?),
        other => {
            return Err(BenchError::Config(format!(
                "unknown command {other:?}; expected run, clickbench, tpch, size, generate, compare, selfbench or queries"
            )));
        }
    };

    if output == OutputFormat::Csv
        && !matches!(
            command,
            Command::Clickbench(_) | Command::Tpch(_) | Command::Queries(_)
        )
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

fn parse_generate(items: &[String]) -> Result<GenerateConfig, BenchError> {
    let mut args = Args::new(items);
    let mut format = None;
    let mut output = None;
    let mut scale = 1.0f64;
    let mut seed = 1u64;
    let mut rows = None;
    let mut skew = Skew::Uniform;

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--format" => {
                let value = args.value(inline, "--format")?;
                format = Some(GenerateFormat::parse(&value).ok_or_else(|| {
                    BenchError::Config(format!(
                        "unknown generate format {value:?}; expected tpch, ssb or hits"
                    ))
                })?);
            }
            "--out" => output = Some(PathBuf::from(args.value(inline, "--out")?)),
            "--scale" => scale = parse_number(&args.value(inline, "--scale")?, "--scale")?,
            "--seed" => seed = parse_number(&args.value(inline, "--seed")?, "--seed")?,
            "--rows" => rows = Some(parse_number(&args.value(inline, "--rows")?, "--rows")?),
            "--skew" => {
                let exponent: f64 = parse_number(&args.value(inline, "--skew")?, "--skew")?;
                skew = Skew::Zipf { exponent };
            }
            "--uniform" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--uniform does not take a value".to_owned(),
                    ));
                }
                skew = Skew::Uniform;
            }
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for generate"
                )));
            }
        }
    }

    if !scale.is_finite() || scale <= 0.0 {
        return Err(BenchError::Config(
            "--scale must be a positive finite number".to_owned(),
        ));
    }
    let format =
        format.ok_or_else(|| BenchError::Config("generate requires --format".to_owned()))?;
    let output = output.ok_or_else(|| BenchError::Config("generate requires --out".to_owned()))?;
    Ok(GenerateConfig {
        format,
        output,
        scale,
        seed,
        rows,
        skew,
    })
}

fn parse_compare(items: &[String]) -> Result<CompareConfig, BenchError> {
    let mut args = Args::new(items);
    let mut baseline = None;
    let mut current = None;
    let mut threshold = 10.0f64;

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--baseline" => baseline = Some(PathBuf::from(args.value(inline, "--baseline")?)),
            "--current" => current = Some(PathBuf::from(args.value(inline, "--current")?)),
            "--threshold" => {
                threshold = parse_number(&args.value(inline, "--threshold")?, "--threshold")?;
            }
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for compare"
                )));
            }
        }
    }

    if !threshold.is_finite() || threshold < 0.0 {
        return Err(BenchError::Config(
            "--threshold must be a non-negative number".to_owned(),
        ));
    }
    let baseline =
        baseline.ok_or_else(|| BenchError::Config("compare requires --baseline".to_owned()))?;
    let current =
        current.ok_or_else(|| BenchError::Config("compare requires --current".to_owned()))?;
    Ok(CompareConfig {
        baseline,
        current,
        threshold: threshold / 100.0,
    })
}

fn parse_selfbench(items: &[String]) -> Result<SelfbenchConfig, BenchError> {
    let mut args = Args::new(items);
    let mut config = SelfbenchConfig::default();
    let mut duration = None;
    let mut transactions = None;

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--server" => {
                config.server_bin = Some(PathBuf::from(args.value(inline, "--server")?));
            }
            "--initdb" => {
                config.initdb_bin = Some(PathBuf::from(args.value(inline, "--initdb")?));
            }
            "--clients" => {
                config.clients = parse_clients(&args.value(inline, "--clients")?)?;
            }
            "--access-methods" => {
                config.access_methods =
                    parse_access_methods(&args.value(inline, "--access-methods")?)?;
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
            "--scale" => config.scale = parse_number(&args.value(inline, "--scale")?, "--scale")?,
            "--seed" => config.seed = parse_number(&args.value(inline, "--seed")?, "--seed")?,
            "--ready-timeout" => {
                let seconds: u64 =
                    parse_number(&args.value(inline, "--ready-timeout")?, "--ready-timeout")?;
                config.ready_timeout = Duration::from_secs(seconds);
            }
            "--query-timeout" => {
                let seconds: u64 =
                    parse_number(&args.value(inline, "--query-timeout")?, "--query-timeout")?;
                config.query_timeout = Duration::from_secs(seconds);
            }
            "--json-out" => {
                config.json_output = PathBuf::from(args.value(inline, "--json-out")?);
            }
            "--md-out" => {
                config.markdown_output = PathBuf::from(args.value(inline, "--md-out")?);
            }
            "--keep" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--keep does not take a value".to_owned(),
                    ));
                }
                config.keep_data_dir = true;
            }
            "--indexes" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--indexes does not take a value".to_owned(),
                    ));
                }
                config.indexes = true;
            }
            "--no-indexes" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--no-indexes does not take a value".to_owned(),
                    ));
                }
                config.indexes = false;
            }
            "--compare-baseline" => {
                config.compare_baseline =
                    Some(PathBuf::from(args.value(inline, "--compare-baseline")?));
            }
            "--analytical" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--analytical does not take a value".to_owned(),
                    ));
                }
                config.analytical = true;
            }
            "--compare-am" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--compare-am does not take a value".to_owned(),
                    ));
                }
                config.compare_am = true;
            }
            "--analytical-scale" => {
                config.analytical_scale = parse_number(
                    &args.value(inline, "--analytical-scale")?,
                    "--analytical-scale",
                )?;
            }
            "--hits-rows" => {
                config.hits_rows =
                    parse_number(&args.value(inline, "--hits-rows")?, "--hits-rows")?;
            }
            "--analytical-json-out" => {
                config.analytical_json_output =
                    PathBuf::from(args.value(inline, "--analytical-json-out")?);
            }
            "--analytical-md-out" => {
                config.analytical_markdown_output =
                    PathBuf::from(args.value(inline, "--analytical-md-out")?);
            }
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for selfbench"
                )));
            }
        }
    }

    match (duration, transactions) {
        (Some(_), Some(_)) => {
            return Err(BenchError::Config(
                "choose either --duration or --transactions, not both".to_owned(),
            ));
        }
        (Some(duration), None) => {
            config.duration = Some(duration);
            config.transactions = None;
        }
        (None, Some(transactions)) => {
            config.duration = None;
            config.transactions = Some(transactions);
        }
        (None, None) => {}
    }
    config.validate()?;
    Ok(config)
}

fn parse_queries(items: &[String]) -> Result<QueriesConfig, BenchError> {
    let mut args = Args::new(items);
    let mut set = None;
    let mut dsn = None;
    let mut compare = None;
    let mut validate = false;
    let mut timeout = Duration::from_secs(60);

    while let Some((flag, inline)) = args.next_flag() {
        match flag.as_str() {
            "--set" => {
                let value = args.value(inline, "--set")?;
                set = Some(QuerySetKind::parse(&value).ok_or_else(|| {
                    BenchError::Config(format!(
                        "unknown query set {value:?}; expected tpch or clickbench"
                    ))
                })?);
            }
            "--dsn" => dsn = Some(Dsn::parse(&args.value(inline, "--dsn")?)?),
            "--compare" => compare = Some(Dsn::parse(&args.value(inline, "--compare")?)?),
            "--validate" => {
                if inline.is_some() {
                    return Err(BenchError::Config(
                        "--validate does not take a value".to_owned(),
                    ));
                }
                validate = true;
            }
            "--timeout" => {
                let seconds: u64 = parse_number(&args.value(inline, "--timeout")?, "--timeout")?;
                timeout = Duration::from_secs(seconds);
            }
            other => {
                return Err(BenchError::Config(format!(
                    "unknown option {other} for queries"
                )));
            }
        }
    }

    if timeout.is_zero() {
        return Err(BenchError::Config(
            "--timeout must be greater than zero".to_owned(),
        ));
    }
    let set = set.ok_or_else(|| BenchError::Config("queries requires --set".to_owned()))?;
    if !validate && dsn.is_none() {
        return Err(BenchError::Config(
            "queries requires --dsn unless --validate is used".to_owned(),
        ));
    }
    Ok(QueriesConfig {
        set,
        dsn,
        compare,
        validate,
        timeout,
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
    generate    Write benchmark data to local files
    compare     Compare two JSON result files
    selfbench   Start a local server and benchmark it
    queries     Run or validate the embedded TPC-H / ClickBench queries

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

GENERATE:
    --format tpch|ssb|hits  Dataset to generate (required)
    --out PATH              Output directory or TSV file (required)
    --scale FACTOR          Scale factor (default 1)
    --seed N                Deterministic seed (default 1)
    --rows N                Row count override for hits
    --skew EXPONENT         Zipf skew for hits
    --uniform               Uniform distribution for hits (default)

COMPARE:
    --baseline FILE         Baseline JSON report (required)
    --current FILE          Current JSON report (required)
    --threshold PERCENT     Regression threshold (default 10)

SELFBENCH:
    --server PATH           postgres binary (default: locate or build)
    --initdb PATH           initdb binary (default: locate or build)
    --clients LIST          Client counts (default 1,4,8)
    --access-methods LIST   heap,rustycolumnar (default both)
    --duration SECONDS      Duration per case (default 2)
    --transactions N        Transactions per case instead of a duration
    --scale N               Workload scale (default 1)
    --seed N                Workload seed (default 1)
    --ready-timeout SECONDS Server readiness deadline (default 30)
    --query-timeout SECONDS Per-case timeout (default 60)
    --json-out FILE         JSON report (default tmp/bench-report.json)
    --md-out FILE           Markdown report (default tmp/bench-report.md)
    --keep                  Keep the temporary data directory
    --no-indexes            Do not attempt CREATE INDEX during setup
    --compare-baseline FILE Compare the new report against this JSON file
    --analytical            Run the TPC-H and ClickBench query sets
    --compare-am            Compare heap and columnar analytical runs
    --analytical-scale F    TPC-H fixture scale (default 0.001)
    --hits-rows N           ClickBench fixture rows (default 1000)
    --analytical-json-out FILE  Analytical JSON report
    --analytical-md-out FILE    Analytical Markdown report

QUERIES:
    --set tpch|clickbench   Embedded query set (required)
    --dsn DSN               Server to run against (required unless validating)
    --compare DSN2          Run the same set against a second server
    --validate              Parse every template with rusty_sql and exit
    --timeout SECONDS       Per-query timeout (default 60)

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
    fn parses_generate() {
        let first = invocation(&[
            "generate",
            "--format",
            "tpch",
            "--out",
            "data",
            "--scale=0.01",
            "--seed",
            "5",
        ]);
        let Command::Generate(config) = first.command else {
            panic!("expected generate");
        };
        assert_eq!(config.format, GenerateFormat::Tpch);
        assert_eq!(config.output, PathBuf::from("data"));
        assert_eq!(config.scale, 0.01);
        assert_eq!(config.seed, 5);
        assert_eq!(config.skew, Skew::Uniform);

        let second = invocation(&[
            "generate",
            "--format=hits",
            "--out",
            "hits.tsv",
            "--rows",
            "10",
            "--skew",
            "1.5",
        ]);
        let Command::Generate(config) = second.command else {
            panic!("expected generate");
        };
        assert_eq!(config.format, GenerateFormat::Hits);
        assert_eq!(config.rows, Some(10));
        assert_eq!(config.skew, Skew::Zipf { exponent: 1.5 });

        assert!(parse_args(args(&["generate", "--format", "hits"])).is_err());
        assert!(
            parse_args(args(&[
                "generate", "--format", "hits", "--out", "x", "--scale", "0"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_compare() {
        let first = invocation(&[
            "compare",
            "--baseline",
            "before.json",
            "--current",
            "after.json",
        ]);
        let Command::Compare(config) = first.command else {
            panic!("expected compare");
        };
        assert_eq!(config.baseline, PathBuf::from("before.json"));
        assert_eq!(config.current, PathBuf::from("after.json"));
        assert_eq!(config.threshold, 0.1);

        let second = invocation(&[
            "compare",
            "--baseline",
            "a.json",
            "--current=b.json",
            "--threshold",
            "25",
        ]);
        let Command::Compare(config) = second.command else {
            panic!("expected compare");
        };
        assert_eq!(config.threshold, 0.25);

        assert!(parse_args(args(&["compare", "--baseline", "a.json"])).is_err());
        assert!(
            parse_args(args(&[
                "compare",
                "--baseline",
                "a.json",
                "--current",
                "b.json",
                "--threshold",
                "-1"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_selfbench_defaults() {
        let invocation = invocation(&["selfbench"]);
        let Command::Selfbench(config) = invocation.command else {
            panic!("expected selfbench");
        };
        assert_eq!(config.clients, vec![1, 4, 8]);
        assert_eq!(config.access_methods, vec!["heap", "rustycolumnar"]);
        assert_eq!(config.duration, Some(Duration::from_secs(2)));
        assert_eq!(config.json_output, PathBuf::from("tmp/bench-report.json"));
        assert_eq!(config.markdown_output, PathBuf::from("tmp/bench-report.md"));
    }

    #[test]
    fn parses_selfbench_options() {
        let invocation = invocation(&[
            "selfbench",
            "--clients",
            "2,4",
            "--access-methods=heap",
            "--transactions",
            "50",
            "--scale",
            "2",
            "--seed",
            "9",
            "--ready-timeout",
            "5",
            "--query-timeout=7",
            "--json-out",
            "a.json",
            "--md-out=b.md",
            "--keep",
            "--no-indexes",
            "--compare-baseline",
            "baseline.json",
            "--analytical",
            "--compare-am",
            "--analytical-scale",
            "0.01",
            "--hits-rows=50",
            "--analytical-json-out",
            "c.json",
            "--analytical-md-out=d.md",
            "--server",
            "/tmp/postgres",
        ]);
        let Command::Selfbench(config) = invocation.command else {
            panic!("expected selfbench");
        };
        assert_eq!(config.clients, vec![2, 4]);
        assert_eq!(config.access_methods, vec!["heap"]);
        assert_eq!(config.duration, None);
        assert_eq!(config.transactions, Some(50));
        assert_eq!(config.scale, 2);
        assert_eq!(config.seed, 9);
        assert_eq!(config.ready_timeout, Duration::from_secs(5));
        assert_eq!(config.query_timeout, Duration::from_secs(7));
        assert_eq!(config.json_output, PathBuf::from("a.json"));
        assert_eq!(config.markdown_output, PathBuf::from("b.md"));
        assert!(config.keep_data_dir);
        assert!(!config.indexes);
        assert_eq!(
            config.compare_baseline,
            Some(PathBuf::from("baseline.json"))
        );
        assert!(config.analytical);
        assert!(config.compare_am);
        assert_eq!(config.analytical_scale, 0.01);
        assert_eq!(config.hits_rows, 50);
        assert_eq!(config.analytical_json_output, PathBuf::from("c.json"));
        assert_eq!(config.analytical_markdown_output, PathBuf::from("d.md"));
        assert_eq!(config.server_bin, Some(PathBuf::from("/tmp/postgres")));
    }

    #[test]
    fn selfbench_rejects_bad_options() {
        assert!(
            parse_args(args(&[
                "selfbench",
                "--duration",
                "1",
                "--transactions",
                "2"
            ]))
            .is_err()
        );
        assert!(parse_args(args(&["selfbench", "--clients", "0"])).is_err());
        assert!(parse_args(args(&["selfbench", "--access-methods", "btree"])).is_err());
        assert!(parse_args(args(&["selfbench", "--duration", "0"])).is_err());
        assert!(parse_args(args(&["selfbench", "--compare-am"])).is_err());
        assert!(parse_args(args(&["selfbench", "--analytical-scale", "0"])).is_err());
    }

    #[test]
    fn parses_queries_command() {
        let first = invocation(&[
            "queries",
            "--set",
            "tpch",
            "--dsn",
            "postgres://localhost/db",
            "--compare",
            "postgres://localhost:5433/db",
            "--timeout",
            "5",
        ]);
        let Command::Queries(config) = first.command else {
            panic!("expected queries");
        };
        assert_eq!(config.set, QuerySetKind::Tpch);
        assert_eq!(config.timeout, Duration::from_secs(5));
        assert!(config.dsn.is_some());
        assert!(config.compare.is_some());
        assert!(!config.validate);

        let second = invocation(&["queries", "--set=clickbench", "--validate"]);
        let Command::Queries(config) = second.command else {
            panic!("expected queries");
        };
        assert_eq!(config.set, QuerySetKind::ClickBench);
        assert!(config.validate);
        assert!(config.dsn.is_none());
    }

    #[test]
    fn queries_rejects_bad_options() {
        assert!(parse_args(args(&["queries", "--validate"])).is_err());
        assert!(parse_args(args(&["queries", "--set", "nope", "--validate"])).is_err());
        assert!(parse_args(args(&["queries", "--set", "tpch"])).is_err());
        assert!(
            parse_args(args(&[
                "queries",
                "--set",
                "tpch",
                "--dsn",
                "postgres://localhost/db",
                "--timeout",
                "0"
            ]))
            .is_err()
        );
    }

    #[test]
    fn rejects_unknown_command() {
        assert!(parse_args(args(&["frobnicate"])).is_err());
    }
}
