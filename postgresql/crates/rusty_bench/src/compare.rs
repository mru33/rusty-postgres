//! Comparison of two JSON result files.
//!
//! The comparison flattens the numeric metrics of the baseline and current
//! reports, pairs them by path, and flags a regression when a metric moved in
//! the wrong direction by more than the configured threshold.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::BenchError;
use crate::report::{Json, format_fixed, render_table};

/// Leaf keys that are treated as comparable metrics.
const METRIC_KEYS: &[&str] = &[
    "tps",
    "p50",
    "p95",
    "p99",
    "p999",
    "p50_us",
    "p95_us",
    "p99_us",
    "ms",
    "bytes",
    "total",
    "heap",
    "indexes_total",
    "ratio",
];

/// Configuration for the compare command.
#[derive(Clone, Debug, PartialEq)]
pub struct CompareConfig {
    /// JSON report from the reference run.
    pub baseline: PathBuf,
    /// JSON report from the run being evaluated.
    pub current: PathBuf,
    /// Regression threshold as a fraction (0.1 means ten percent).
    pub threshold: f64,
}

/// One metric compared between two runs.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricDelta {
    /// Flattened metric path, such as `latency_us.p99` or `queries.q1.sql.ms`.
    pub metric: String,
    /// Baseline value, if present.
    pub baseline: Option<f64>,
    /// Current value, if present.
    pub current: Option<f64>,
    /// `current - baseline`, if both are present.
    pub absolute: Option<f64>,
    /// `absolute / baseline`, if the baseline is non-zero.
    pub relative: Option<f64>,
    /// Whether the metric regressed by more than the threshold.
    pub regression: bool,
}

/// Result of comparing two JSON reports.
#[derive(Clone, Debug, PartialEq)]
pub struct CompareReport {
    /// Regression threshold as a fraction.
    pub threshold: f64,
    /// One entry per metric, sorted by name.
    pub metrics: Vec<MetricDelta>,
}

impl CompareReport {
    /// The number of flagged regressions.
    pub fn regressions(&self) -> usize {
        self.metrics
            .iter()
            .filter(|metric| metric.regression)
            .count()
    }

    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        let metrics = self
            .metrics
            .iter()
            .map(|metric| {
                Json::Object(vec![
                    ("metric".to_owned(), Json::string(&metric.metric)),
                    (
                        "baseline".to_owned(),
                        metric
                            .baseline
                            .map_or(Json::Null, |value| Json::f64(value, 6)),
                    ),
                    (
                        "current".to_owned(),
                        metric
                            .current
                            .map_or(Json::Null, |value| Json::f64(value, 6)),
                    ),
                    (
                        "absolute".to_owned(),
                        metric
                            .absolute
                            .map_or(Json::Null, |value| Json::f64(value, 6)),
                    ),
                    (
                        "relative".to_owned(),
                        metric
                            .relative
                            .map_or(Json::Null, |value| Json::f64(value, 6)),
                    ),
                    ("regression".to_owned(), Json::Bool(metric.regression)),
                ])
            })
            .collect();
        Json::Object(vec![
            ("threshold".to_owned(), Json::f64(self.threshold, 6)),
            (
                "regressions".to_owned(),
                Json::u64(self.regressions() as u64),
            ),
            ("metrics".to_owned(), Json::Array(metrics)),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders a human-readable comparison table.
    pub fn render_table(&self) -> String {
        let rows: Vec<Vec<String>> = self
            .metrics
            .iter()
            .map(|metric| {
                vec![
                    metric.metric.clone(),
                    metric
                        .baseline
                        .map_or("-".to_owned(), |value| format_fixed(value, 3)),
                    metric
                        .current
                        .map_or("-".to_owned(), |value| format_fixed(value, 3)),
                    metric
                        .absolute
                        .map_or("-".to_owned(), |value| format_signed(value, 3)),
                    metric.relative.map_or("-".to_owned(), |value| {
                        format!("{}%", format_signed(value * 100.0, 2))
                    }),
                    if metric.regression {
                        "REGRESSION".to_owned()
                    } else {
                        String::new()
                    },
                ]
            })
            .collect();
        let mut out = render_table(
            &["metric", "baseline", "current", "delta", "delta %", "flag"],
            &rows,
        );
        out.push_str(&format!(
            "\n{} metric(s), {} regression(s) beyond {}%\n",
            self.metrics.len(),
            self.regressions(),
            format_fixed(self.threshold * 100.0, 2)
        ));
        out
    }
}

fn format_signed(value: f64, decimals: usize) -> String {
    let formatted = format_fixed(value, decimals);
    if value > 0.0 {
        format!("+{formatted}")
    } else {
        formatted
    }
}

/// Compares two parsed reports.
pub fn compare_values(baseline: &Json, current: &Json, threshold: f64) -> CompareReport {
    let mut baseline_metrics = BTreeMap::new();
    let mut current_metrics = BTreeMap::new();
    flatten(baseline, &mut Vec::new(), &mut baseline_metrics);
    flatten(current, &mut Vec::new(), &mut current_metrics);

    let mut names: Vec<&String> = baseline_metrics
        .keys()
        .chain(current_metrics.keys())
        .collect();
    names.sort();
    names.dedup();

    let metrics = names
        .into_iter()
        .map(|name| {
            let baseline = baseline_metrics.get(name).copied();
            let current = current_metrics.get(name).copied();
            let absolute = match (baseline, current) {
                (Some(baseline), Some(current)) => Some(current - baseline),
                _ => None,
            };
            let relative = match (baseline, absolute) {
                (Some(baseline), Some(absolute)) if baseline != 0.0 => Some(absolute / baseline),
                _ => None,
            };
            let regression = relative.is_some_and(|relative| {
                let worse = if higher_is_better(name) {
                    -relative
                } else {
                    relative
                };
                worse > threshold
            });
            MetricDelta {
                metric: name.clone(),
                baseline,
                current,
                absolute,
                relative,
                regression,
            }
        })
        .collect();

    CompareReport { threshold, metrics }
}

/// Reads and compares two JSON report files.
pub fn run_compare(config: &CompareConfig) -> Result<CompareReport, BenchError> {
    if !config.threshold.is_finite() || config.threshold < 0.0 {
        return Err(BenchError::Config(
            "regression threshold must be a non-negative number".to_owned(),
        ));
    }
    let baseline = read_json(&config.baseline)?;
    let current = read_json(&config.current)?;
    Ok(compare_values(&baseline, &current, config.threshold))
}

fn read_json(path: &PathBuf) -> Result<Json, BenchError> {
    let text = std::fs::read_to_string(path)?;
    Json::parse(&text).map_err(|error| BenchError::Parse(format!("{}: {error}", path.display())))
}

fn higher_is_better(metric: &str) -> bool {
    metric == "tps" || metric.ends_with(".tps")
}

fn flatten(value: &Json, path: &mut Vec<String>, out: &mut BTreeMap<String, f64>) {
    match value {
        Json::Object(entries) => {
            for (key, value) in entries {
                if key == "name" {
                    continue;
                }
                path.push(key.clone());
                flatten(value, path, out);
                path.pop();
            }
        }
        Json::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let label = match item {
                    Json::Object(entries) => entries
                        .iter()
                        .find(|(key, _)| key == "name")
                        .and_then(|(_, value)| match value {
                            Json::String(name) => Some(name.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| index.to_string()),
                    _ => index.to_string(),
                };
                path.push(label);
                flatten(item, path, out);
                path.pop();
            }
        }
        Json::Number(text) => {
            if let Ok(number) = text.parse::<f64>() {
                if path
                    .last()
                    .is_some_and(|key| METRIC_KEYS.contains(&key.as_str()))
                {
                    out.insert(path.join("."), number);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(entries: &[(&str, f64)]) -> Json {
        Json::Object(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), Json::f64(*value, 3)))
                .collect(),
        )
    }

    fn metric<'a>(report: &'a CompareReport, name: &str) -> &'a MetricDelta {
        report
            .metrics
            .iter()
            .find(|metric| metric.metric == name)
            .unwrap_or_else(|| panic!("missing metric {name}"))
    }

    #[test]
    fn flags_tps_regression() {
        let baseline = object(&[("tps", 100.0)]);
        let current = object(&[("tps", 80.0)]);
        let report = compare_values(&baseline, &current, 0.1);
        let tps = metric(&report, "tps");
        assert_eq!(tps.absolute, Some(-20.0));
        assert_eq!(tps.relative, Some(-0.2));
        assert!(tps.regression);
        assert_eq!(report.regressions(), 1);
    }

    #[test]
    fn flags_latency_regression() {
        let baseline = Json::Object(vec![(
            "latency_us".to_owned(),
            object(&[("p50", 10.0), ("p95", 20.0), ("p99", 30.0)]),
        )]);
        let current = Json::Object(vec![(
            "latency_us".to_owned(),
            object(&[("p50", 10.0), ("p95", 21.0), ("p99", 40.0)]),
        )]);
        let report = compare_values(&baseline, &current, 0.1);
        assert!(!metric(&report, "latency_us.p50").regression);
        assert!(!metric(&report, "latency_us.p95").regression);
        assert!(metric(&report, "latency_us.p99").regression);
    }

    #[test]
    fn improvements_are_not_regressions() {
        let baseline = object(&[("tps", 100.0), ("p99", 100.0)]);
        let current = object(&[("tps", 120.0), ("p99", 90.0)]);
        let report = compare_values(&baseline, &current, 0.1);
        assert!(!metric(&report, "tps").regression);
        assert!(!metric(&report, "p99").regression);
        assert_eq!(report.regressions(), 0);
    }

    #[test]
    fn changes_below_the_threshold_are_not_flagged() {
        let baseline = object(&[("tps", 100.0), ("p99", 100.0)]);
        let current = object(&[("tps", 95.0), ("p99", 105.0)]);
        let report = compare_values(&baseline, &current, 0.1);
        assert_eq!(report.regressions(), 0);
    }

    #[test]
    fn extracts_per_query_and_storage_metrics() {
        let baseline = Json::Object(vec![
            (
                "queries".to_owned(),
                Json::Array(vec![Json::Object(vec![
                    ("name".to_owned(), Json::string("q1.sql")),
                    ("ms".to_owned(), Json::f64(10.0, 3)),
                ])]),
            ),
            (
                "tables".to_owned(),
                Json::Array(vec![Json::Object(vec![
                    ("name".to_owned(), Json::string("public.t")),
                    ("total".to_owned(), Json::u64(1000)),
                    ("heap".to_owned(), Json::u64(600)),
                    ("indexes_total".to_owned(), Json::u64(400)),
                ])]),
            ),
        ]);
        let current = Json::Object(vec![
            (
                "queries".to_owned(),
                Json::Array(vec![Json::Object(vec![
                    ("name".to_owned(), Json::string("q1.sql")),
                    ("ms".to_owned(), Json::f64(15.0, 3)),
                ])]),
            ),
            (
                "tables".to_owned(),
                Json::Array(vec![Json::Object(vec![
                    ("name".to_owned(), Json::string("public.t")),
                    ("total".to_owned(), Json::u64(1500)),
                    ("heap".to_owned(), Json::u64(600)),
                    ("indexes_total".to_owned(), Json::u64(900)),
                ])]),
            ),
        ]);
        let report = compare_values(&baseline, &current, 0.1);
        assert!(metric(&report, "queries.q1.sql.ms").regression);
        assert!(metric(&report, "tables.public.t.total").regression);
        assert!(!metric(&report, "tables.public.t.heap").regression);
        assert!(metric(&report, "tables.public.t.indexes_total").regression);
    }

    #[test]
    fn missing_metrics_have_no_delta() {
        let baseline = object(&[("tps", 100.0)]);
        let current = object(&[("p99", 10.0)]);
        let report = compare_values(&baseline, &current, 0.1);
        let tps = metric(&report, "tps");
        assert_eq!(tps.current, None);
        assert_eq!(tps.absolute, None);
        assert!(!tps.regression);
        let p99 = metric(&report, "p99");
        assert_eq!(p99.baseline, None);
        assert_eq!(p99.relative, None);
    }

    #[test]
    fn zero_baseline_has_no_relative_delta() {
        let baseline = object(&[("bytes", 0.0)]);
        let current = object(&[("bytes", 10.0)]);
        let report = compare_values(&baseline, &current, 0.1);
        let bytes = metric(&report, "bytes");
        assert_eq!(bytes.absolute, Some(10.0));
        assert_eq!(bytes.relative, None);
        assert!(!bytes.regression);
    }

    #[test]
    fn report_renders_table_and_json() {
        let baseline = object(&[("tps", 100.0)]);
        let current = object(&[("tps", 50.0)]);
        let report = compare_values(&baseline, &current, 0.1);
        let table = report.render_table();
        assert!(table.contains("REGRESSION"));
        assert!(table.contains("-50.00%"));
        assert!(table.contains("1 regression(s) beyond 10.00%"));
        let json = report.render_json();
        assert!(json.contains("\"regression\": true"));
        assert_eq!(Json::parse(&json).unwrap(), report.to_json());
    }

    #[test]
    fn corrupt_baseline_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("rusty_bench_compare_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let baseline = dir.join("baseline.json");
        let current = dir.join("current.json");
        std::fs::write(&baseline, "{ not json").unwrap();
        std::fs::write(&current, "{\"tps\": 1}").unwrap();
        let config = CompareConfig {
            baseline,
            current,
            threshold: 0.1,
        };
        assert!(matches!(run_compare(&config), Err(BenchError::Parse(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
