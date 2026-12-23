//! Sharding of pg_regress schedules.
//!
//! A schedule is a list of groups that must run in order: later groups often
//! use tables, functions or indexes created by earlier ones. [`plan_shard`]
//! assigns whole groups to shards while keeping a dependent group in the same
//! shard as the group it depends on.
//!
//! Dependencies are inferred from the SQL text: object names created by
//! `CREATE ...` statements are recorded, and a later test that mentions such a
//! name is considered dependent on the creating group. `test_setup` is handled
//! specially: it is the common fixture and runs first in every shard, so every
//! shard is self-contained (each shard must use its own database, or shards
//! must run sequentially).
//!
//! Fallbacks for unanalyzable cases: a test whose SQL file cannot be read, or
//! which contains `EXECUTE` or psql `\gset`/`\gexec`/`\copy`/`\if` commands, is
//! assumed to depend on the immediately preceding group. Function bodies are
//! treated as opaque. When a group depends on several groups assigned to
//! different shards, it joins the shard of its earliest dependency and the
//! remaining dependencies are listed in [`ShardPlan::dependencies`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::report::{
    EntryStatus, ReportEntry, ReportError, RunReport, json_string, parse_json, report_from_json,
};
use crate::schedule::{Group, Schedule};

/// JSON schema identifier for shard reports.
pub const SHARD_SCHEMA: &str = "rusty_testkit.shard.v1";

/// Fraction of imbalance above which [`ShardBalance::warning`] is set.
pub const IMBALANCE_WARNING: f64 = 0.25;

/// A 1-based shard selection such as `2/4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardSpec {
    /// 1-based shard index.
    pub index: usize,
    /// Total number of shards.
    pub total: usize,
}

impl ShardSpec {
    /// Parse `N/M`.
    pub fn parse(value: &str) -> Result<Self, ShardError> {
        let (index, total) = value
            .split_once('/')
            .ok_or_else(|| ShardError::new(format!("expected N/M for --shard, got: {value}")))?;
        let index: usize = index
            .parse()
            .map_err(|_| ShardError::new(format!("invalid shard number: {index}")))?;
        let total: usize = total
            .parse()
            .map_err(|_| ShardError::new(format!("invalid shard count: {total}")))?;
        if total == 0 {
            return Err(ShardError::new("shard count must be at least 1"));
        }
        if index == 0 || index > total {
            return Err(ShardError::new(format!(
                "shard {index} is out of range for {total} shards"
            )));
        }
        Ok(Self { index, total })
    }
}

/// A sharding error with a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardError {
    /// Description of the problem.
    pub message: String,
}

impl ShardError {
    /// Create an error with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ShardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ShardError {}

/// A dependency that could not be kept inside one shard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossShardDependency {
    /// Test that depends on another shard.
    pub test: String,
    /// Test (in the other shard) it depends on.
    pub depends_on: String,
    /// Why the dependency exists.
    pub reason: String,
}

/// Load of one shard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardLoad {
    /// 1-based shard index.
    pub shard: usize,
    /// Number of assigned tests.
    pub tests: usize,
    /// Estimated duration, from a baseline report when available.
    pub estimated_duration: Duration,
}

/// Balance across all shards.
#[derive(Debug, Clone, PartialEq)]
pub struct ShardBalance {
    /// Per-shard loads, in shard order.
    pub shards: Vec<ShardLoad>,
    /// `(max - min) / max` over estimated durations (0 when everything is 0).
    pub imbalance: f64,
    /// Whether the imbalance exceeds [`IMBALANCE_WARNING`].
    pub warning: bool,
}

impl ShardBalance {
    /// Render a human-readable balance block.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for load in &self.shards {
            out.push_str(&format!(
                "shard {}/{}: {} tests, ~{:.3}s\n",
                load.shard,
                self.shards.len(),
                load.tests,
                load.estimated_duration.as_secs_f64()
            ));
        }
        out.push_str(&format!(
            "imbalance: {:.1}%{}",
            self.imbalance * 100.0,
            if self.warning {
                " (warning: exceeds 25%)"
            } else {
                ""
            }
        ));
        out.push('\n');
        out
    }

    fn to_json(&self) -> String {
        let loads: Vec<String> = self
            .shards
            .iter()
            .map(|load| {
                format!(
                    "{{ \"shard\": {}, \"tests\": {}, \"estimated_duration_ms\": {} }}",
                    load.shard,
                    load.tests,
                    load.estimated_duration.as_millis()
                )
            })
            .collect();
        format!(
            "{{ \"imbalance\": {:.4}, \"warning\": {}, \"shards\": [{}] }}",
            self.imbalance,
            self.warning,
            loads.join(", ")
        )
    }
}

/// The part of a sharded schedule assigned to one shard.
#[derive(Debug, Clone, PartialEq)]
pub struct ShardPlan {
    /// Requested shard.
    pub shard: ShardSpec,
    /// Groups to run, in schedule order. `test_setup` comes first when the
    /// schedule contains it.
    pub groups: Vec<Vec<String>>,
    /// Dependencies of this shard's tests on other shards.
    pub dependencies: Vec<CrossShardDependency>,
    /// Load of every shard.
    pub balance: ShardBalance,
}

/// Assign schedule groups to shards and return the plan for `shard`.
///
/// `durations` supplies per-test estimates (typically from a previous JSON
/// report); unknown tests get the average known duration (or one second when
/// the map is empty).
pub fn plan_shard(
    schedule: &Schedule,
    inputdir: &Path,
    shard: ShardSpec,
    durations: &BTreeMap<String, Duration>,
) -> ShardPlan {
    let mut setup: Vec<String> = Vec::new();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for group in &schedule.groups {
        let mut rest = Vec::new();
        for test in &group.tests {
            if test == "test_setup" {
                if setup.is_empty() {
                    setup.push(test.clone());
                }
            } else {
                rest.push(test.clone());
            }
        }
        if !rest.is_empty() {
            groups.push(rest);
        }
    }

    let dependencies = analyze_groups(&groups, inputdir);
    let default = average_duration(durations);
    let mut shard_of_group = vec![0usize; groups.len()];
    let mut loads: Vec<ShardLoad> = (1..=shard.total)
        .map(|index| ShardLoad {
            shard: index,
            tests: 0,
            estimated_duration: Duration::ZERO,
        })
        .collect();
    let mut cross: Vec<CrossShardDependency> = Vec::new();

    for (group_index, group) in groups.iter().enumerate() {
        let group_dependencies: Vec<&GroupDependency> = dependencies
            .iter()
            .filter(|dependency| dependency.group == group_index)
            .collect();
        let chosen = if let Some(first) = group_dependencies
            .iter()
            .min_by_key(|dependency| dependency.depends_on)
        {
            shard_of_group[first.depends_on]
        } else {
            (0..shard.total)
                .min_by_key(|index| {
                    (
                        loads[*index].estimated_duration,
                        loads[*index].tests,
                        *index,
                    )
                })
                .expect("at least one shard")
        };
        for dependency in &group_dependencies {
            let owner_shard = shard_of_group[dependency.depends_on];
            if owner_shard != chosen {
                cross.push(CrossShardDependency {
                    test: dependency.test.clone(),
                    depends_on: dependency.on_test.clone(),
                    reason: format!(
                        "{}; dependency is in shard {}",
                        dependency.reason,
                        owner_shard + 1
                    ),
                });
            }
        }
        shard_of_group[group_index] = chosen;
        loads[chosen].tests += group.len();
        loads[chosen].estimated_duration += group
            .iter()
            .map(|test| durations.get(test).copied().unwrap_or(default))
            .sum::<Duration>();
    }

    let mut assigned: Vec<Vec<String>> = Vec::new();
    if !setup.is_empty() {
        assigned.push(setup);
    }
    assigned.extend(
        groups
            .iter()
            .enumerate()
            .filter(|(index, _)| shard_of_group[*index] == shard.index - 1)
            .map(|(_, group)| group.clone()),
    );

    let max = loads
        .iter()
        .map(|load| load.estimated_duration)
        .max()
        .unwrap_or_default();
    let min = loads
        .iter()
        .map(|load| load.estimated_duration)
        .min()
        .unwrap_or_default();
    let imbalance = if max.is_zero() {
        0.0
    } else {
        (max.as_secs_f64() - min.as_secs_f64()) / max.as_secs_f64()
    };
    let visible: BTreeSet<&str> = assigned.iter().flatten().map(String::as_str).collect();
    let dependencies = cross
        .into_iter()
        .filter(|dependency| visible.contains(dependency.test.as_str()))
        .collect();

    ShardPlan {
        shard,
        groups: assigned,
        dependencies,
        balance: ShardBalance {
            shards: loads,
            imbalance,
            warning: imbalance > IMBALANCE_WARNING,
        },
    }
}

fn average_duration(durations: &BTreeMap<String, Duration>) -> Duration {
    if durations.is_empty() {
        return Duration::from_secs(1);
    }
    let total: Duration = durations.values().copied().sum();
    total / durations.len() as u32
}

#[derive(Debug, Clone)]
struct GroupDependency {
    group: usize,
    depends_on: usize,
    test: String,
    on_test: String,
    reason: String,
}

fn analyze_groups(groups: &[Vec<String>], inputdir: &Path) -> Vec<GroupDependency> {
    let mut owners: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut dependencies = Vec::new();
    let mut seen: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (group_index, group) in groups.iter().enumerate() {
        let mut created: Vec<(String, String)> = Vec::new();
        for test in group {
            let path = inputdir.join("sql").join(format!("{test}.sql"));
            let facts = match fs::read_to_string(&path) {
                Ok(sql) => analyze_sql(&sql),
                Err(_) => SqlFacts {
                    created: Vec::new(),
                    referenced: BTreeSet::new(),
                    unanalyzable: true,
                },
            };
            for name in &facts.referenced {
                if let Some((owner_group, owner_test)) = owners.get(name) {
                    if *owner_group < group_index && seen.insert((group_index, *owner_group)) {
                        dependencies.push(GroupDependency {
                            group: group_index,
                            depends_on: *owner_group,
                            test: test.clone(),
                            on_test: owner_test.clone(),
                            reason: format!("references object `{name}`"),
                        });
                    }
                }
            }
            if facts.unanalyzable && group_index > 0 && seen.insert((group_index, group_index - 1))
            {
                dependencies.push(GroupDependency {
                    group: group_index,
                    depends_on: group_index - 1,
                    test: test.clone(),
                    on_test: groups[group_index - 1].first().cloned().unwrap_or_default(),
                    reason: "unanalyzable SQL; assumed to follow the previous group".to_string(),
                });
            }
            for name in facts.created {
                created.push((name, test.clone()));
            }
        }
        for (name, test) in created {
            owners.entry(name).or_insert((group_index, test));
        }
    }
    dependencies
}

struct SqlFacts {
    created: Vec<String>,
    referenced: BTreeSet<String>,
    unanalyzable: bool,
}

fn analyze_sql(sql: &str) -> SqlFacts {
    let words = sql_words(sql);
    let mut created = Vec::new();
    let mut index = 0;
    while index < words.len() {
        if words[index] == "create" {
            let mut cursor = index + 1;
            while cursor < words.len()
                && matches!(
                    words[cursor].as_str(),
                    "or" | "replace"
                        | "temp"
                        | "temporary"
                        | "unlogged"
                        | "unique"
                        | "global"
                        | "local"
                )
            {
                cursor += 1;
            }
            if cursor < words.len() {
                let kind = words[cursor].as_str();
                cursor += 1;
                if is_creating_kind(kind) {
                    while cursor < words.len()
                        && matches!(
                            words[cursor].as_str(),
                            "if" | "not"
                                | "exists"
                                | "concurrently"
                                | "materialized"
                                | "foreign"
                                | "data"
                                | "wrapper"
                                | "access"
                                | "method"
                                | "search"
                                | "or"
                                | "replace"
                        )
                    {
                        cursor += 1;
                    }
                    if cursor < words.len() {
                        let mut name = words[cursor].clone();
                        cursor += 1;
                        while cursor + 1 < words.len()
                            && words[cursor] == "."
                            && words[cursor + 1] != "."
                        {
                            name.push('.');
                            name.push_str(&words[cursor + 1]);
                            cursor += 2;
                        }
                        if let Some(last) = name.rsplit('.').next() {
                            created.push(last.to_string());
                        }
                        created.push(name);
                    }
                }
            }
        }
        index += 1;
    }
    let referenced: BTreeSet<String> = words
        .iter()
        .filter(|word| word.as_str() != ".")
        .cloned()
        .collect();
    let unanalyzable = sql.lines().any(|line| {
        let line = line.trim_start();
        ["\\gset", "\\gexec", "\\copy", "\\if"]
            .iter()
            .any(|command| line.starts_with(command))
    }) || words.iter().any(|word| word == "execute");
    SqlFacts {
        created,
        referenced,
        unanalyzable,
    }
}

fn is_creating_kind(kind: &str) -> bool {
    matches!(
        kind,
        "table"
            | "index"
            | "view"
            | "sequence"
            | "schema"
            | "type"
            | "domain"
            | "function"
            | "procedure"
            | "aggregate"
            | "operator"
            | "role"
            | "user"
            | "tablespace"
            | "extension"
            | "collation"
            | "conversion"
            | "cast"
            | "trigger"
            | "rule"
            | "policy"
            | "publication"
            | "subscription"
            | "statistics"
            | "database"
            | "access"
            | "text"
            | "foreign"
            | "materialized"
    )
}

fn sql_words(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut words = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => index = skip_quoted(bytes, index, b'\''),
            b'"' => {
                let mut cursor = index + 1;
                let mut value = String::new();
                while cursor < bytes.len() {
                    if bytes[cursor] == b'"' {
                        if bytes.get(cursor + 1) == Some(&b'"') {
                            value.push('"');
                            cursor += 2;
                            continue;
                        }
                        cursor += 1;
                        break;
                    }
                    let ch = sql[cursor..].chars().next().expect("in bounds");
                    value.push(ch);
                    cursor += ch.len_utf8();
                }
                words.push(value.to_ascii_lowercase());
                index = cursor;
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let mut nesting = 1usize;
                index += 2;
                while index < bytes.len() && nesting > 0 {
                    if bytes.get(index) == Some(&b'/') && bytes.get(index + 1) == Some(&b'*') {
                        nesting += 1;
                        index += 2;
                    } else if bytes.get(index) == Some(&b'*') && bytes.get(index + 1) == Some(&b'/')
                    {
                        nesting -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
            }
            b'$' => match skip_dollar_quoted(sql, index) {
                Some(end) => index = end,
                None => index += 1,
            },
            b'.' => {
                words.push(".".to_string());
                index += 1;
            }
            byte if byte.is_ascii_alphanumeric() || byte == b'_' => {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                words.push(sql[start..index].to_ascii_lowercase());
            }
            _ => index += 1,
        }
    }
    words
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

fn skip_dollar_quoted(sql: &str, start: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    if bytes.get(index) != Some(&b'$') {
        return None;
    }
    let tag = &sql[start..=index];
    let body = index + 1;
    sql[body..]
        .find(tag)
        .map(|offset| body + offset + tag.len())
}

/// Filter a schedule down to the tests that failed in a previous report.
///
/// Schedule order and group structure are preserved (which keeps dependencies
/// safe), empty groups are dropped, and `test_setup` is retained when the
/// schedule contains it so the fixture still exists.
pub fn filter_for_rerun(schedule: &Schedule, failing: &BTreeSet<String>) -> Schedule {
    let groups = schedule
        .groups
        .iter()
        .map(|group| Group {
            tests: group
                .tests
                .iter()
                .filter(|test| failing.contains(test.as_str()) || test.as_str() == "test_setup")
                .cloned()
                .collect(),
        })
        .filter(|group| !group.tests.is_empty())
        .collect();
    Schedule { groups }
}

/// One shard's saved report.
#[derive(Debug, Clone)]
pub struct ShardReport {
    /// 1-based shard index.
    pub shard: usize,
    /// Total number of shards.
    pub total_shards: usize,
    /// Per-test results for this shard.
    pub report: RunReport,
    /// Load balance of the whole split.
    pub balance: ShardBalance,
    /// Cross-shard dependencies observed for this shard.
    pub dependencies: Vec<CrossShardDependency>,
}

impl ShardReport {
    /// Serialize as JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!("  \"schema\": {},\n", json_string(SHARD_SCHEMA)));
        out.push_str(&format!("  \"shard\": {},\n", self.shard));
        out.push_str(&format!("  \"total_shards\": {},\n", self.total_shards));
        out.push_str(&format!("  \"balance\": {},\n", self.balance.to_json()));
        out.push_str("  \"dependencies\": [");
        if self.dependencies.is_empty() {
            out.push_str("],\n");
        } else {
            out.push('\n');
            for (index, dependency) in self.dependencies.iter().enumerate() {
                let comma = if index + 1 == self.dependencies.len() {
                    ""
                } else {
                    ","
                };
                out.push_str(&format!(
                    "    {{ \"test\": {}, \"depends_on\": {}, \"reason\": {} }}{comma}\n",
                    json_string(&dependency.test),
                    json_string(&dependency.depends_on),
                    json_string(&dependency.reason)
                ));
            }
            out.push_str("  ],\n");
        }
        out.push_str(&format!(
            "  \"report\": {}",
            self.report.to_json().trim_end()
        ));
        out.push_str("\n}\n");
        out
    }

    /// Parse a shard report written by [`ShardReport::to_json`].
    pub fn from_json(text: &str) -> Result<Self, ReportError> {
        let value = parse_json(text)?;
        let shard = value
            .get("shard")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| ReportError::new("shard report has no `shard` number"))?
            as usize;
        let total_shards = value
            .get("total_shards")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| ReportError::new("shard report has no `total_shards` number"))?
            as usize;
        let report_value = value
            .get("report")
            .ok_or_else(|| ReportError::new("shard report has no `report` object"))?;
        let report = report_from_json(report_value)?;
        let balance_value = value.get("balance");
        let balance = match balance_value {
            Some(balance) => {
                let shards = balance
                    .get("shards")
                    .and_then(|value| value.as_array())
                    .map(|shards| {
                        shards
                            .iter()
                            .map(|entry| ShardLoad {
                                shard: entry.get("shard").and_then(|v| v.as_u64()).unwrap_or(0)
                                    as usize,
                                tests: entry.get("tests").and_then(|v| v.as_u64()).unwrap_or(0)
                                    as usize,
                                estimated_duration: Duration::from_millis(
                                    entry
                                        .get("estimated_duration_ms")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0),
                                ),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let imbalance = balance
                    .get("imbalance")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.0);
                let warning = balance
                    .get("warning")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                ShardBalance {
                    shards,
                    imbalance,
                    warning,
                }
            }
            None => ShardBalance {
                shards: Vec::new(),
                imbalance: 0.0,
                warning: false,
            },
        };
        let dependencies = value
            .get("dependencies")
            .and_then(|value| value.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        Some(CrossShardDependency {
                            test: entry.get("test")?.as_str()?.to_string(),
                            depends_on: entry.get("depends_on")?.as_str()?.to_string(),
                            reason: entry
                                .get("reason")
                                .and_then(|value| value.as_str())
                                .unwrap_or("")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            shard,
            total_shards,
            report,
            balance,
            dependencies,
        })
    }
}

/// Merge shard reports into one report.
///
/// Shards are merged in `(total_shards, shard)` order. Duplicate test names
/// (for example a replicated `test_setup`) keep one entry: the worst status
/// wins (`TIMEOUT` > `FAIL` > `PASS`), otherwise the first occurrence.
pub fn aggregate_shards(reports: &[ShardReport]) -> RunReport {
    let mut sorted: Vec<&ShardReport> = reports.iter().collect();
    sorted.sort_by_key(|report| (report.total_shards, report.shard));
    let mut entries: Vec<ReportEntry> = Vec::new();
    let mut positions: BTreeMap<String, usize> = BTreeMap::new();
    for shard in sorted {
        for entry in &shard.report.entries {
            match positions.get(&entry.name) {
                Some(&index) => {
                    if severity(entry.status) > severity(entries[index].status) {
                        entries[index] = entry.clone();
                    }
                }
                None => {
                    positions.insert(entry.name.clone(), entries.len());
                    entries.push(entry.clone());
                }
            }
        }
    }
    RunReport::new("aggregate", "", entries)
}

fn severity(status: EntryStatus) -> u8 {
    match status {
        EntryStatus::Pass => 0,
        EntryStatus::Fail => 1,
        EntryStatus::Timeout => 2,
    }
}

/// Read every `*.json` shard report in `dir`, sorted by file name.
pub fn read_shard_reports(dir: &Path) -> io::Result<Vec<ShardReport>> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path)?;
            ShardReport::from_json(&text).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", path.display()),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty_testkit_shard_{label}_{}_{unique}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join("sql")).expect("create temp dir");
        dir
    }

    fn write_sql(dir: &Path, name: &str, sql: &str) {
        fs::write(dir.join("sql").join(format!("{name}.sql")), sql).expect("write sql");
    }

    fn schedule(groups: &[&[&str]]) -> Schedule {
        Schedule {
            groups: groups
                .iter()
                .map(|tests| Group {
                    tests: tests.iter().map(|test| test.to_string()).collect(),
                })
                .collect(),
        }
    }

    fn durations(entries: &[(&str, u64)]) -> BTreeMap<String, Duration> {
        entries
            .iter()
            .map(|(name, millis)| (name.to_string(), Duration::from_millis(*millis)))
            .collect()
    }

    fn shard_with(plan: &ShardPlan, test: &str) -> bool {
        plan.groups.iter().flatten().any(|name| name == test)
    }

    #[test]
    fn parses_shard_specs() {
        assert_eq!(
            ShardSpec::parse("2/4"),
            Ok(ShardSpec { index: 2, total: 4 })
        );
        assert!(ShardSpec::parse("0/4").is_err());
        assert!(ShardSpec::parse("5/4").is_err());
        assert!(ShardSpec::parse("2").is_err());
        assert!(ShardSpec::parse("2/x").is_err());
        assert!(ShardSpec::parse("2/0").is_err());
    }

    #[test]
    fn single_shard_matches_unsharded_order() {
        let dir = temp_dir("single");
        write_sql(&dir, "test_setup", "CREATE TABLE fixture (a int);");
        write_sql(&dir, "a", "CREATE TABLE a_t (x int);");
        write_sql(&dir, "b", "SELECT * FROM a_t;");
        let schedule = schedule(&[&["test_setup"], &["a"], &["b"]]);
        let plan = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 1 },
            &BTreeMap::new(),
        );
        assert_eq!(plan.groups, schedule.run_order());
        assert!(plan.dependencies.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependent_groups_share_a_shard() {
        let dir = temp_dir("dependency");
        write_sql(&dir, "test_setup", "CREATE TABLE fixture (a int);");
        write_sql(
            &dir,
            "creator",
            "CREATE TABLE shared_t (a int); CREATE INDEX shared_idx ON shared_t (a);",
        );
        write_sql(&dir, "user", "SELECT * FROM shared_t WHERE a > 0;");
        let schedule = schedule(&[&["test_setup"], &["creator"], &["user"]]);
        let plan = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 4 },
            &BTreeMap::new(),
        );
        assert!(shard_with(&plan, "creator"));
        assert!(shard_with(&plan, "user"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicting_dependencies_are_reported() {
        let dir = temp_dir("cross_shard");
        write_sql(&dir, "a", "CREATE TABLE x (i int);");
        write_sql(&dir, "b", "CREATE TABLE y (i int);");
        write_sql(&dir, "c", "SELECT * FROM x, y;");
        let schedule = schedule(&[&["a"], &["b"], &["c"]]);
        let plan = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 2 },
            &BTreeMap::new(),
        );
        assert!(shard_with(&plan, "a"));
        assert!(shard_with(&plan, "c"));
        assert!(
            plan.dependencies
                .iter()
                .any(|dependency| dependency.test == "c" && dependency.depends_on == "b"),
            "{:?}",
            plan.dependencies
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_runs_in_every_shard() {
        let dir = temp_dir("setup_everywhere");
        write_sql(&dir, "test_setup", "CREATE TABLE fixture (a int);");
        for name in ["a", "b", "c", "d"] {
            write_sql(&dir, name, "SELECT 1;");
        }
        let schedule = schedule(&[&["test_setup"], &["a"], &["b"], &["c"], &["d"]]);
        for index in 1..=3 {
            let plan = plan_shard(
                &schedule,
                &dir,
                ShardSpec { index, total: 3 },
                &BTreeMap::new(),
            );
            assert_eq!(plan.groups[0], vec!["test_setup".to_string()]);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn independent_groups_are_balanced() {
        let dir = temp_dir("balanced");
        let mut groups: Vec<Vec<String>> = Vec::new();
        for index in 0..10 {
            let name = format!("t{index}");
            write_sql(&dir, &name, "SELECT 1;");
            groups.push(vec![name]);
        }
        let schedule = Schedule {
            groups: groups
                .iter()
                .map(|tests| Group {
                    tests: tests.clone(),
                })
                .collect(),
        };
        let first = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 2 },
            &BTreeMap::new(),
        );
        let second = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 2, total: 2 },
            &BTreeMap::new(),
        );
        assert_eq!(first.groups.len(), 5);
        assert_eq!(second.groups.len(), 5);
        assert!(!first.balance.warning);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserved_order_within_a_shard() {
        let dir = temp_dir("order");
        for name in ["a", "b", "c", "d"] {
            write_sql(&dir, name, "SELECT 1;");
        }
        let schedule = schedule(&[&["a"], &["b"], &["c"], &["d"]]);
        let plan = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 2 },
            &BTreeMap::new(),
        );
        let names: Vec<&str> = plan.groups.iter().flatten().map(String::as_str).collect();
        // The shard's groups must keep schedule order, whatever was assigned.
        let positions: Vec<usize> = names
            .iter()
            .map(|name| {
                ["a", "b", "c", "d"]
                    .iter()
                    .position(|x| x == name)
                    .expect("known")
            })
            .collect();
        let mut ordered = positions.clone();
        ordered.sort_unstable();
        assert_eq!(positions, ordered);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unanalyzable_test_follows_previous_group() {
        let dir = temp_dir("unanalyzable");
        write_sql(&dir, "a", "CREATE TABLE a_t (x int);");
        // b.sql is missing: it is unanalyzable and must follow a.
        let schedule = schedule(&[&["a"], &["b"]]);
        let plan = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 4 },
            &BTreeMap::new(),
        );
        assert!(shard_with(&plan, "a"));
        assert!(shard_with(&plan, "b"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imbalance_warning_uses_estimated_durations() {
        let dir = temp_dir("imbalance");
        write_sql(&dir, "slow", "SELECT 1;");
        write_sql(&dir, "fast1", "SELECT 1;");
        write_sql(&dir, "fast2", "SELECT 1;");
        write_sql(&dir, "fast3", "SELECT 1;");
        let schedule = schedule(&[&["slow"], &["fast1"], &["fast2"], &["fast3"]]);
        let estimates = durations(&[
            ("slow", 10_000),
            ("fast1", 100),
            ("fast2", 100),
            ("fast3", 100),
        ]);
        let plan = plan_shard(
            &schedule,
            &dir,
            ShardSpec { index: 1, total: 2 },
            &estimates,
        );
        assert!(plan.balance.warning, "{}", plan.balance.render());
        assert!(plan.balance.imbalance > IMBALANCE_WARNING);
        assert!(plan.balance.render().contains("warning"));

        let balanced = durations(&[
            ("slow", 100),
            ("fast1", 100),
            ("fast2", 100),
            ("fast3", 100),
        ]);
        let plan = plan_shard(&schedule, &dir, ShardSpec { index: 1, total: 2 }, &balanced);
        assert!(!plan.balance.warning, "{}", plan.balance.render());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shard_report_json_roundtrips() {
        let report = RunReport::new(
            "schedule",
            "cat",
            vec![ReportEntry::new(
                "a",
                EntryStatus::Fail,
                Duration::from_millis(12),
                "ERROR: boom",
            )],
        );
        let shard = ShardReport {
            shard: 2,
            total_shards: 4,
            report,
            balance: ShardBalance {
                shards: vec![ShardLoad {
                    shard: 1,
                    tests: 3,
                    estimated_duration: Duration::from_millis(30),
                }],
                imbalance: 0.5,
                warning: true,
            },
            dependencies: vec![CrossShardDependency {
                test: "a".to_string(),
                depends_on: "b".to_string(),
                reason: "references object `x`".to_string(),
            }],
        };
        let parsed = ShardReport::from_json(&shard.to_json()).expect("parse");
        assert_eq!(parsed.shard, 2);
        assert_eq!(parsed.total_shards, 4);
        assert_eq!(parsed.report.entries[0].name, "a");
        assert_eq!(parsed.report.entries[0].status, EntryStatus::Fail);
        assert_eq!(parsed.report.entries[0].duration, Duration::from_millis(12));
        assert!(parsed.balance.warning);
        assert_eq!(parsed.balance.shards[0].tests, 3);
        assert_eq!(parsed.dependencies[0].depends_on, "b");
    }

    #[test]
    fn aggregation_is_deterministic_and_prefers_worst_status() {
        let make = |shard: usize, entries: Vec<ReportEntry>| ShardReport {
            shard,
            total_shards: 2,
            report: RunReport::new("schedule", "cat", entries),
            balance: ShardBalance {
                shards: Vec::new(),
                imbalance: 0.0,
                warning: false,
            },
            dependencies: Vec::new(),
        };
        let first = make(
            2,
            vec![
                ReportEntry::new("shared", EntryStatus::Pass, Duration::from_millis(1), ""),
                ReportEntry::new("b", EntryStatus::Pass, Duration::from_millis(1), ""),
            ],
        );
        let second = make(
            1,
            vec![
                ReportEntry::new(
                    "shared",
                    EntryStatus::Timeout,
                    Duration::from_millis(2),
                    "timed out",
                ),
                ReportEntry::new("a", EntryStatus::Pass, Duration::from_millis(1), ""),
            ],
        );
        let merged = aggregate_shards(&[first, second]);
        let names: Vec<&str> = merged
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec!["shared", "a", "b"]);
        assert_eq!(merged.entries[0].status, EntryStatus::Timeout);
        assert_eq!(merged.summary.total, 3);
        assert_eq!(merged.summary.passed, 2);
    }

    #[test]
    fn rerun_filter_keeps_order_and_setup() {
        let schedule = schedule(&[&["test_setup", "a"], &["b", "c"], &["d"]]);
        let failing: BTreeSet<String> = ["d", "b"].iter().map(|name| name.to_string()).collect();
        let filtered = filter_for_rerun(&schedule, &failing);
        assert_eq!(
            filtered.groups,
            vec![
                Group {
                    tests: vec!["test_setup".to_string()]
                },
                Group {
                    tests: vec!["b".to_string()]
                },
                Group {
                    tests: vec!["d".to_string()]
                },
            ]
        );
    }

    #[test]
    fn rerun_filter_drops_everything_when_nothing_failed() {
        let schedule = schedule(&[&["a"], &["b"]]);
        let filtered = filter_for_rerun(&schedule, &BTreeSet::new());
        assert!(filtered.groups.is_empty());
    }
}
