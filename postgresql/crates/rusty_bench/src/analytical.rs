//! Analytical runners driven by local files: ClickBench and TPC-H.
//!
//! Nothing here fetches data from the network: the TSV file, the `.tbl` files
//! and the query files are all read from the local filesystem.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusty_client::Client;

use crate::BenchError;
use crate::dsn::Dsn;
use crate::report::{Json, format_fixed, render_csv, render_table};
use crate::workload::Script;

/// Configuration shared by the analytical runners.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalyticalConfig {
    /// Server to connect to.
    pub dsn: Dsn,
    /// Local TSV file (ClickBench) or directory of `.tbl` files (TPC-H).
    pub data: PathBuf,
    /// Optional table name override (ClickBench; defaults to `hits`).
    pub table: Option<String>,
    /// Optional schema SQL file run before loading.
    pub schema: Option<PathBuf>,
    /// Query file or directory of query files.
    pub queries: PathBuf,
}

/// One query's timing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryTiming {
    /// Query label (file name, plus `#n` when a file has several statements).
    pub name: String,
    /// Wall-clock duration.
    pub elapsed: Duration,
    /// Rows returned by the last result set.
    pub rows: usize,
    /// Error message when the query failed.
    pub error: Option<String>,
}

/// Results of an analytical run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalyticalReport {
    /// Suite label (`clickbench` or `tpch`).
    pub suite: String,
    /// Per-query timings in execution order.
    pub queries: Vec<QueryTiming>,
}

impl AnalyticalReport {
    /// Total time spent in queries.
    pub fn total(&self) -> Duration {
        self.queries.iter().map(|query| query.elapsed).sum()
    }

    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        let queries = self
            .queries
            .iter()
            .map(|query| {
                Json::Object(vec![
                    ("name".to_owned(), Json::string(&query.name)),
                    (
                        "ms".to_owned(),
                        Json::f64(query.elapsed.as_secs_f64() * 1000.0, 3),
                    ),
                    ("rows".to_owned(), Json::u64(query.rows as u64)),
                    (
                        "error".to_owned(),
                        query.error.clone().map_or(Json::Null, Json::String),
                    ),
                ])
            })
            .collect();
        Json::Object(vec![
            ("suite".to_owned(), Json::string(&self.suite)),
            (
                "total_ms".to_owned(),
                Json::f64(self.total().as_secs_f64() * 1000.0, 3),
            ),
            ("queries".to_owned(), Json::Array(queries)),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders a human-readable table.
    pub fn render_table(&self) -> String {
        let rows: Vec<Vec<String>> = self
            .queries
            .iter()
            .map(|query| {
                vec![
                    query.name.clone(),
                    format_fixed(query.elapsed.as_secs_f64() * 1000.0, 3),
                    query.rows.to_string(),
                    query.error.clone().unwrap_or_default(),
                ]
            })
            .collect();
        let mut out = render_table(&["query", "ms", "rows", "error"], &rows);
        out.push_str(&format!(
            "\ntotal: {} ms\n",
            format_fixed(self.total().as_secs_f64() * 1000.0, 3)
        ));
        out
    }

    /// Renders per-query results as CSV.
    pub fn render_csv(&self) -> String {
        let rows: Vec<Vec<String>> = self
            .queries
            .iter()
            .map(|query| {
                vec![
                    query.name.clone(),
                    format_fixed(query.elapsed.as_secs_f64() * 1000.0, 3),
                    query.rows.to_string(),
                    query.error.clone().unwrap_or_default(),
                ]
            })
            .collect();
        render_csv(&["query", "ms", "rows", "error"], &rows)
    }
}

/// Loads a ClickBench TSV and runs the query files.
pub fn run_clickbench(config: &AnalyticalConfig) -> Result<AnalyticalReport, BenchError> {
    let text = std::fs::read_to_string(&config.data)?;
    let columns = infer_tsv_columns(&text)?;
    let table = config.table.as_deref().unwrap_or("hits");

    let mut client = Client::connect(config.dsn.to_client_options())?;
    match &config.schema {
        Some(schema) => run_schema_file(&mut client, schema)?,
        None => {
            client.simple_query(&clickbench_create_sql(table, &columns))?;
        }
    }

    let rows = tsv_rows(&text);
    if !rows.is_empty() {
        let copy = format!("COPY {} FROM STDIN", quote_identifier(table));
        client.copy_in(&copy, rows.as_bytes())?;
    }

    let files = collect_query_files(&config.queries)?;
    let queries = run_query_files(&mut client, &files)?;
    let _ = client.close();
    Ok(AnalyticalReport {
        suite: "clickbench".to_owned(),
        queries,
    })
}

/// Loads TPC-H `.tbl` files and runs the query files.
pub fn run_tpch(config: &AnalyticalConfig) -> Result<AnalyticalReport, BenchError> {
    let tables = tpch_data_files(&config.data)?;

    let mut client = Client::connect(config.dsn.to_client_options())?;
    match &config.schema {
        Some(schema) => run_schema_file(&mut client, schema)?,
        None => {
            for statement in tpch_schema_sql() {
                client.simple_query(&statement)?;
            }
        }
    }

    for (table, path) in &tables {
        let text = std::fs::read_to_string(path)?;
        let data = tpch_copy_data(&text);
        let copy = format!(
            "COPY {} FROM STDIN WITH (FORMAT text, DELIMITER '|')",
            quote_identifier(table)
        );
        client.copy_in(&copy, data.as_bytes())?;
    }

    let files = collect_query_files(&config.queries)?;
    let queries = run_query_files(&mut client, &files)?;
    let _ = client.close();
    Ok(AnalyticalReport {
        suite: "tpch".to_owned(),
        queries,
    })
}

fn run_schema_file(client: &mut Client, path: &Path) -> Result<(), BenchError> {
    let script = Script::from_path(path)?;
    for statement in script.statements() {
        client.simple_query(statement)?;
    }
    Ok(())
}

fn run_query_files(client: &mut Client, files: &[PathBuf]) -> Result<Vec<QueryTiming>, BenchError> {
    let mut timings = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(file)?;
        let script = Script::parse(&text)?;
        let multiple = script.statements().len() > 1;
        for (index, statement) in script.statements().iter().enumerate() {
            let name = if multiple {
                format!("{}#{}", file.display(), index + 1)
            } else {
                file.display().to_string()
            };
            let started = Instant::now();
            let result = client.simple_query(statement);
            let elapsed = started.elapsed();
            match result {
                Ok(results) => timings.push(QueryTiming {
                    name,
                    elapsed,
                    rows: results.last().map_or(0, |result| result.rows.len()),
                    error: None,
                }),
                Err(error) => timings.push(QueryTiming {
                    name,
                    elapsed,
                    rows: 0,
                    error: Some(error.to_string()),
                }),
            }
        }
    }
    Ok(timings)
}

/// The header line of a TSV file, used as column names.
pub fn infer_tsv_columns(text: &str) -> Result<Vec<String>, BenchError> {
    let header = text.lines().next().unwrap_or("");
    let header = header.trim_start_matches('\u{feff}').trim_end_matches('\r');
    if header.is_empty() {
        return Err(BenchError::Parse("TSV file has no header line".to_owned()));
    }
    Ok(header
        .split('\t')
        .enumerate()
        .map(|(index, name)| {
            let name = name.trim();
            if name.is_empty() {
                format!("column{}", index + 1)
            } else {
                name.to_owned()
            }
        })
        .collect())
}

/// Everything after the first line of a TSV file.
pub fn tsv_rows(text: &str) -> &str {
    text.split_once('\n').map_or("", |(_, rows)| rows)
}

/// The `CREATE TABLE` for an inferred ClickBench TSV, with every column as
/// `text`.
pub fn clickbench_create_sql(table: &str, columns: &[String]) -> String {
    let columns: Vec<String> = columns
        .iter()
        .map(|column| format!("{} text", quote_identifier(column)))
        .collect();
    format!(
        "DROP TABLE IF EXISTS {};\nCREATE TABLE {} ({});",
        quote_identifier(table),
        quote_identifier(table),
        columns.join(", ")
    )
}

/// Normalizes TPC-H `.tbl` text for `COPY ... DELIMITER '|'`.
///
/// The final delimiter on each line is removed (otherwise it would introduce a
/// spurious empty column) and line endings become `\n`.
pub fn tpch_copy_data(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let line = line.strip_suffix('|').unwrap_or(line);
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The TPC-H table load order (parents before children).
pub fn tpch_table_order() -> &'static [&'static str] {
    &[
        "region", "nation", "customer", "supplier", "part", "partsupp", "orders", "lineitem",
    ]
}

/// The default TPC-H schema.
pub fn tpch_schema_sql() -> Vec<String> {
    let mut statements = Vec::new();
    for table in tpch_table_order().iter().rev() {
        statements.push(format!("DROP TABLE IF EXISTS {table}"));
    }
    statements.extend([
        "CREATE TABLE region (r_regionkey integer, r_name char(25), r_comment varchar(152))"
            .to_owned(),
        "CREATE TABLE nation (n_nationkey integer, n_name char(25), n_regionkey integer, \
         n_comment varchar(152))"
            .to_owned(),
        "CREATE TABLE customer (c_custkey integer, c_name varchar(25), c_address varchar(40), \
         c_nationkey integer, c_phone char(15), c_acctbal numeric(15,2), c_mktsegment char(10), \
         c_comment varchar(117))"
            .to_owned(),
        "CREATE TABLE supplier (s_suppkey integer, s_name char(25), s_address varchar(40), \
         s_nationkey integer, s_phone char(15), s_acctbal numeric(15,2), s_comment varchar(101))"
            .to_owned(),
        "CREATE TABLE part (p_partkey integer, p_name varchar(55), p_mfgr char(25), \
         p_brand char(10), p_type varchar(25), p_size integer, p_container char(10), \
         p_retailprice numeric(15,2), p_comment varchar(23))"
            .to_owned(),
        "CREATE TABLE partsupp (ps_partkey integer, ps_suppkey integer, ps_availqty integer, \
         ps_supplycost numeric(15,2), ps_comment varchar(199))"
            .to_owned(),
        "CREATE TABLE orders (o_orderkey integer, o_custkey integer, o_orderstatus char(1), \
         o_totalprice numeric(15,2), o_orderdate date, o_orderpriority char(15), \
         o_clerk char(15), o_shippriority integer, o_comment varchar(79))"
            .to_owned(),
        "CREATE TABLE lineitem (l_orderkey integer, l_partkey integer, l_suppkey integer, \
         l_linenumber integer, l_quantity numeric(15,2), l_extendedprice numeric(15,2), \
         l_discount numeric(15,2), l_tax numeric(15,2), l_returnflag char(1), \
         l_linestatus char(1), l_shipdate date, l_commitdate date, l_receiptdate date, \
         l_shipinstruct char(25), l_shipmode char(10), l_comment varchar(44))"
            .to_owned(),
    ]);
    statements
}

/// Finds `.tbl` files for a TPC-H data directory and pairs them with tables.
pub fn tpch_data_files(path: &Path) -> Result<Vec<(String, PathBuf)>, BenchError> {
    if path.is_file() {
        let table = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| {
                BenchError::Config(format!(
                    "cannot derive a table name from {}",
                    path.display()
                ))
            })?;
        return Ok(vec![(table.to_owned(), path.to_path_buf())]);
    }
    if !path.is_dir() {
        return Err(BenchError::Config(format!(
            "{} is not a file or directory",
            path.display()
        )));
    }

    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_path = entry.path();
        if !entry.file_type()?.is_file()
            || file_path.extension().and_then(|e| e.to_str()) != Some("tbl")
        {
            continue;
        }
        if let Some(table) = file_path.file_stem().and_then(|stem| stem.to_str()) {
            files.push((table.to_owned(), file_path));
        }
    }
    files.sort_by_key(|(table, _)| {
        let order = tpch_table_order()
            .iter()
            .position(|known| known == table)
            .unwrap_or(usize::MAX);
        (order, table.clone())
    });
    if files.is_empty() {
        return Err(BenchError::Config(format!(
            "no .tbl files found in {}",
            path.display()
        )));
    }
    Ok(files)
}

/// Collects query files: a single file, or all regular files in a directory
/// sorted by name.
pub fn collect_query_files(path: &Path) -> Result<Vec<PathBuf>, BenchError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Err(BenchError::Config(format!(
            "{} is not a file or directory",
            path.display()
        )));
    }

    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_path = entry.path();
        let hidden = file_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'));
        if entry.file_type()?.is_file() && !hidden {
            files.push(file_path);
        }
    }
    files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    if files.is_empty() {
        return Err(BenchError::Config(format!(
            "no query files found in {}",
            path.display()
        )));
    }
    Ok(files)
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rusty_bench_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn infers_tsv_columns_and_handles_bom() {
        let columns =
            infer_tsv_columns("\u{feff}EventTime\tURL\t\tUserID\r\n1\tx\t2\t3\n").unwrap();
        assert_eq!(columns, ["EventTime", "URL", "column3", "UserID"]);
    }

    #[test]
    fn rejects_empty_tsv_header() {
        assert!(matches!(infer_tsv_columns(""), Err(BenchError::Parse(_))));
        assert!(matches!(
            infer_tsv_columns("\n1\t2"),
            Err(BenchError::Parse(_))
        ));
    }

    #[test]
    fn create_sql_quotes_identifiers() {
        let sql = clickbench_create_sql(
            "hit\"s",
            &["EventTime".to_owned(), "weird\"name".to_owned()],
        );
        assert!(sql.contains("DROP TABLE IF EXISTS \"hit\"\"s\";"));
        assert!(
            sql.contains("CREATE TABLE \"hit\"\"s\" (\"EventTime\" text, \"weird\"\"name\" text);")
        );
    }

    #[test]
    fn tsv_rows_skips_the_header() {
        assert_eq!(tsv_rows("a\tb\n1\t2\n3\t4\n"), "1\t2\n3\t4\n");
        assert_eq!(tsv_rows("a\tb\n"), "");
        assert_eq!(tsv_rows("a\tb"), "");
    }

    #[test]
    fn tpch_copy_data_strips_the_trailing_delimiter() {
        let input = "1|a|10.5|\n2|b|20.0|\n";
        assert_eq!(tpch_copy_data(input), "1|a|10.5\n2|b|20.0\n");
        assert_eq!(tpch_copy_data("1|a|\r\n"), "1|a\n");
    }

    #[test]
    fn tpch_schema_covers_every_table() {
        let statements = tpch_schema_sql().join("\n");
        for table in tpch_table_order() {
            assert!(
                statements.contains(&format!("CREATE TABLE {table}")),
                "{table}"
            );
        }
        assert!(statements.contains("l_extendedprice"));
    }

    #[test]
    fn query_files_are_sorted_and_filtered() {
        let dir = temp_dir("queries");
        std::fs::write(dir.join("b.sql"), "SELECT 2").unwrap();
        std::fs::write(dir.join("a.sql"), "SELECT 1").unwrap();
        std::fs::write(dir.join(".hidden"), "SELECT 0").unwrap();

        let files = collect_query_files(&dir).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.sql", "b.sql"]);

        let single = collect_query_files(&dir.join("b.sql")).unwrap();
        assert_eq!(single.len(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn analytical_report_renders() {
        let report = AnalyticalReport {
            suite: "clickbench".to_owned(),
            queries: vec![
                QueryTiming {
                    name: "q1.sql".to_owned(),
                    elapsed: Duration::from_millis(12),
                    rows: 3,
                    error: None,
                },
                QueryTiming {
                    name: "q2.sql".to_owned(),
                    elapsed: Duration::from_millis(5),
                    rows: 0,
                    error: Some("bad query".to_owned()),
                },
            ],
        };
        let csv = report.render_csv();
        assert!(csv.starts_with("query,ms,rows,error\n"));
        assert!(csv.contains("q1.sql,12.000,3,"));
        assert!(csv.contains("q2.sql,5.000,0,bad query"));

        let json = report.render_json();
        assert!(json.contains("\"suite\": \"clickbench\""));
        assert!(json.contains("\"total_ms\": 17.000"));
        assert!(json.contains("\"error\": null"));

        let table = report.render_table();
        assert!(table.contains("q1.sql"));
        assert!(table.contains("total: 17.000 ms"));
    }
}
