//! Storage-size measurements.
//!
//! Sizes come from the server's own functions: `pg_database_size`,
//! `pg_total_relation_size`, `pg_relation_size` and per-index
//! `pg_relation_size`. The comparison mode runs the same queries against a
//! second server and reports the ratio, which is how the project measures
//! "less storage than PostgreSQL".

use rusty_client::{Client, QueryResult};

use crate::BenchError;
use crate::dsn::Dsn;
use crate::report::{Json, format_fixed, render_table};

/// Configuration for the size command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeConfig {
    /// Server to measure.
    pub dsn: Dsn,
    /// Optional second server to compare against.
    pub compare: Option<Dsn>,
    /// Databases to measure; empty means the current database.
    pub databases: Vec<String>,
    /// Tables to measure.
    pub tables: Vec<String>,
}

/// A database and its on-disk size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseSize {
    /// Database name.
    pub name: String,
    /// `pg_database_size` in bytes.
    pub bytes: u64,
}

/// An index and its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSize {
    /// Index name.
    pub name: String,
    /// `pg_relation_size` of the index in bytes.
    pub bytes: u64,
}

/// A table's storage footprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSize {
    /// Table name as given on the command line.
    pub name: String,
    /// `pg_total_relation_size` in bytes.
    pub total: u64,
    /// `pg_relation_size` (the main heap) in bytes.
    pub heap: u64,
    /// Per-index sizes.
    pub indexes: Vec<IndexSize>,
}

impl TableSize {
    /// The sum of all index sizes.
    pub fn index_total(&self) -> u64 {
        self.indexes.iter().map(|index| index.bytes).sum()
    }
}

/// One size measured on two servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeComparison {
    /// What was measured, such as `database app` or `table public.t`.
    pub label: String,
    /// Size on the first server (the baseline).
    pub first: u64,
    /// Size on the second server (the one being compared).
    pub second: u64,
}

impl SizeComparison {
    /// `second / first`, or `None` when the baseline is zero.
    pub fn ratio(&self) -> Option<f64> {
        (self.first != 0).then(|| self.second as f64 / self.first as f64)
    }
}

/// Results of the size command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeReport {
    /// Database sizes from the first server.
    pub databases: Vec<DatabaseSize>,
    /// Table sizes from the first server.
    pub tables: Vec<TableSize>,
    /// Two-server comparisons, when `--compare` was given.
    pub comparisons: Vec<SizeComparison>,
}

impl SizeReport {
    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        let databases = self
            .databases
            .iter()
            .map(|database| {
                Json::Object(vec![
                    ("name".to_owned(), Json::string(&database.name)),
                    ("bytes".to_owned(), Json::u64(database.bytes)),
                ])
            })
            .collect();
        let tables = self
            .tables
            .iter()
            .map(|table| {
                Json::Object(vec![
                    ("name".to_owned(), Json::string(&table.name)),
                    ("total".to_owned(), Json::u64(table.total)),
                    ("heap".to_owned(), Json::u64(table.heap)),
                    ("indexes_total".to_owned(), Json::u64(table.index_total())),
                    (
                        "indexes".to_owned(),
                        Json::Array(
                            table
                                .indexes
                                .iter()
                                .map(|index| {
                                    Json::Object(vec![
                                        ("name".to_owned(), Json::string(&index.name)),
                                        ("bytes".to_owned(), Json::u64(index.bytes)),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect();
        let comparisons = self
            .comparisons
            .iter()
            .map(|comparison| {
                Json::Object(vec![
                    ("label".to_owned(), Json::string(&comparison.label)),
                    ("first".to_owned(), Json::u64(comparison.first)),
                    ("second".to_owned(), Json::u64(comparison.second)),
                    (
                        "ratio".to_owned(),
                        comparison
                            .ratio()
                            .map_or(Json::Null, |ratio| Json::f64(ratio, 4)),
                    ),
                ])
            })
            .collect();
        Json::Object(vec![
            ("databases".to_owned(), Json::Array(databases)),
            ("tables".to_owned(), Json::Array(tables)),
            ("comparisons".to_owned(), Json::Array(comparisons)),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders the report as human-readable tables.
    pub fn render_table(&self) -> String {
        let mut out = String::new();
        if !self.databases.is_empty() {
            out.push_str("databases\n");
            let rows: Vec<Vec<String>> = self
                .databases
                .iter()
                .map(|database| vec![database.name.clone(), database.bytes.to_string()])
                .collect();
            out.push_str(&render_table(&["name", "bytes"], &rows));
            out.push('\n');
        }
        if !self.tables.is_empty() {
            out.push_str("tables\n");
            let rows: Vec<Vec<String>> = self
                .tables
                .iter()
                .map(|table| {
                    vec![
                        table.name.clone(),
                        table.total.to_string(),
                        table.heap.to_string(),
                        table.index_total().to_string(),
                    ]
                })
                .collect();
            out.push_str(&render_table(&["name", "total", "heap", "indexes"], &rows));
            out.push('\n');

            let index_rows: Vec<Vec<String>> = self
                .tables
                .iter()
                .flat_map(|table| {
                    table.indexes.iter().map(move |index| {
                        vec![
                            table.name.clone(),
                            index.name.clone(),
                            index.bytes.to_string(),
                        ]
                    })
                })
                .collect();
            if !index_rows.is_empty() {
                out.push_str("indexes\n");
                out.push_str(&render_table(&["table", "index", "bytes"], &index_rows));
                out.push('\n');
            }
        }
        if !self.comparisons.is_empty() {
            out.push_str("comparison (second / first)\n");
            let rows: Vec<Vec<String>> = self
                .comparisons
                .iter()
                .map(|comparison| {
                    vec![
                        comparison.label.clone(),
                        comparison.first.to_string(),
                        comparison.second.to_string(),
                        comparison
                            .ratio()
                            .map_or("-".to_owned(), |ratio| format_fixed(ratio, 4)),
                    ]
                })
                .collect();
            out.push_str(&render_table(&["label", "first", "second", "ratio"], &rows));
        }
        out
    }
}

/// Connects, measures and optionally compares two servers.
pub fn run_size(config: &SizeConfig) -> Result<SizeReport, BenchError> {
    let mut client = Client::connect(config.dsn.to_client_options())?;
    let databases = database_sizes(&mut client, &config.databases)?;
    let tables = table_sizes(&mut client, &config.tables)?;

    let mut comparisons = Vec::new();
    if let Some(compare) = &config.compare {
        let mut other = Client::connect(compare.to_client_options())?;
        let other_databases = database_sizes(&mut other, &config.databases)?;
        let other_tables = table_sizes(&mut other, &config.tables)?;
        for (first, second) in databases.iter().zip(&other_databases) {
            comparisons.push(SizeComparison {
                label: format!("database {}", first.name),
                first: first.bytes,
                second: second.bytes,
            });
        }
        for (first, second) in tables.iter().zip(&other_tables) {
            comparisons.push(SizeComparison {
                label: format!("table {}", first.name),
                first: first.total,
                second: second.total,
            });
        }
        let _ = other.close();
    }
    let _ = client.close();
    Ok(SizeReport {
        databases,
        tables,
        comparisons,
    })
}

/// Measures each database; an empty list measures the current database.
pub fn database_sizes(
    client: &mut Client,
    names: &[String],
) -> Result<Vec<DatabaseSize>, BenchError> {
    let names = if names.is_empty() {
        vec![current_database(client)?]
    } else {
        names.to_vec()
    };
    let mut sizes = Vec::with_capacity(names.len());
    for name in names {
        let sql = format!("SELECT pg_database_size({})", quote_literal(&name));
        let bytes = first_u64(&client.simple_query(&sql)?)?;
        sizes.push(DatabaseSize { name, bytes });
    }
    Ok(sizes)
}

/// Measures total, heap and per-index sizes for each table.
pub fn table_sizes(client: &mut Client, names: &[String]) -> Result<Vec<TableSize>, BenchError> {
    let mut sizes = Vec::with_capacity(names.len());
    for name in names {
        let total = relation_size(client, "pg_total_relation_size", name)?;
        let heap = relation_size(client, "pg_relation_size", name)?;
        let indexes = index_sizes(client, name).unwrap_or_default();
        sizes.push(TableSize {
            name: name.clone(),
            total,
            heap,
            indexes,
        });
    }
    Ok(sizes)
}

fn current_database(client: &mut Client) -> Result<String, BenchError> {
    let result = client.simple_query("SELECT current_database()")?;
    let row = result
        .iter()
        .flat_map(|result| result.rows.iter())
        .next()
        .ok_or_else(|| BenchError::Parse("current_database() returned no rows".to_owned()))?;
    Ok(cell(row, 0)?.to_owned())
}

fn relation_size(client: &mut Client, function: &str, table: &str) -> Result<u64, BenchError> {
    let sql = format!("SELECT {function}({})", quote_literal(table));
    first_u64(&client.simple_query(&sql)?)
}

fn index_sizes(client: &mut Client, table: &str) -> Result<Vec<IndexSize>, BenchError> {
    let sql = format!(
        "SELECT c.relname, pg_relation_size(c.oid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE i.indrelid = {}::regclass ORDER BY c.relname",
        quote_literal(table)
    );
    let result = client.simple_query(&sql)?;
    let mut indexes = Vec::new();
    for row in result.iter().flat_map(|result| result.rows.iter()) {
        indexes.push(IndexSize {
            name: cell(row, 0)?.to_owned(),
            bytes: cell(row, 1)?
                .parse()
                .map_err(|_| BenchError::Parse("index size is not a number".to_owned()))?,
        });
    }
    Ok(indexes)
}

fn first_u64(results: &[QueryResult]) -> Result<u64, BenchError> {
    let row = results
        .iter()
        .flat_map(|result| result.rows.iter())
        .next()
        .ok_or_else(|| BenchError::Parse("size query returned no rows".to_owned()))?;
    cell(row, 0)?
        .parse()
        .map_err(|_| BenchError::Parse("size is not a number".to_owned()))
}

fn cell(row: &[Option<Vec<u8>>], index: usize) -> Result<&str, BenchError> {
    let value = row
        .get(index)
        .and_then(|value| value.as_deref())
        .ok_or_else(|| BenchError::Parse(format!("size query column {index} is NULL")))?;
    std::str::from_utf8(value)
        .map_err(|_| BenchError::Parse("size query returned invalid UTF-8".to_owned()))
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_ratio() {
        let comparison = SizeComparison {
            label: "database app".to_owned(),
            first: 200,
            second: 50,
        };
        assert_eq!(comparison.ratio(), Some(0.25));

        let zero = SizeComparison {
            label: "database empty".to_owned(),
            first: 0,
            second: 10,
        };
        assert_eq!(zero.ratio(), None);
    }

    #[test]
    fn table_index_total() {
        let table = TableSize {
            name: "public.t".to_owned(),
            total: 1000,
            heap: 600,
            indexes: vec![
                IndexSize {
                    name: "t_pkey".to_owned(),
                    bytes: 300,
                },
                IndexSize {
                    name: "t_idx".to_owned(),
                    bytes: 100,
                },
            ],
        };
        assert_eq!(table.index_total(), 400);
    }

    #[test]
    fn report_renders_tables_and_ratios() {
        let report = SizeReport {
            databases: vec![DatabaseSize {
                name: "app".to_owned(),
                bytes: 1024,
            }],
            tables: vec![TableSize {
                name: "public.t".to_owned(),
                total: 500,
                heap: 400,
                indexes: vec![IndexSize {
                    name: "t_pkey".to_owned(),
                    bytes: 100,
                }],
            }],
            comparisons: vec![SizeComparison {
                label: "database app".to_owned(),
                first: 1024,
                second: 512,
            }],
        };
        let table = report.render_table();
        assert!(table.contains("databases"));
        assert!(table.contains("app"));
        assert!(table.contains("t_pkey"));
        assert!(table.contains("comparison (second / first)"));
        assert!(table.contains("0.5000"));

        let json = report.render_json();
        assert!(json.contains("\"databases\""));
        assert!(json.contains("\"ratio\": 0.5000"));
        assert!(json.contains("\"indexes_total\": 100"));
    }

    #[test]
    fn quote_literal_escapes_quotes() {
        assert_eq!(quote_literal("plain"), "'plain'");
        assert_eq!(quote_literal("it's"), "'it''s'");
    }
}
