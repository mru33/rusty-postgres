//! `EXPLAIN` option handling and output formats.
//!
//! [`ExplainOptions`] interprets the options of an `EXPLAIN` statement
//! (`ANALYZE`, `VERBOSE`, `COSTS`, `BUFFERS`, `TIMING`, `SUMMARY`, `FORMAT`).
//! [`render`] turns a plan, plus the analysed metrics when `ANALYZE` ran it,
//! into PostgreSQL-style text, JSON, XML or YAML.

use std::fmt::Write as _;

use rusty_exec::AnalyzedPlan;
use rusty_exec::metrics::NodeMetrics;
use rusty_planner::explain::describe_node;
use rusty_planner::plan::Plan;
use rusty_sql::ast::ExplainStmt;

use crate::error::DbError;

/// Output format of `EXPLAIN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExplainFormat {
    Text,
    Json,
    Xml,
    Yaml,
}

/// Interpreted `EXPLAIN` options.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExplainOptions {
    pub analyze: bool,
    pub verbose: bool,
    pub costs: bool,
    pub buffers: bool,
    pub timing: bool,
    pub summary: bool,
    pub format: ExplainFormat,
}

impl Default for ExplainOptions {
    fn default() -> Self {
        Self {
            analyze: false,
            verbose: false,
            costs: true,
            buffers: false,
            timing: true,
            summary: true,
            format: ExplainFormat::Text,
        }
    }
}

impl ExplainOptions {
    /// Interprets the options of an `EXPLAIN` statement.
    ///
    /// # Errors
    ///
    /// Returns `22023` for an unknown option, an invalid Boolean value or an
    /// unknown format.
    pub(crate) fn parse(statement: &ExplainStmt) -> Result<Self, DbError> {
        let mut options = Self {
            analyze: statement.analyze,
            verbose: statement.verbose,
            ..Self::default()
        };
        for option in &statement.options {
            match option.name.as_str() {
                "ANALYZE" => options.analyze = boolean_option(&option.name, option.value.as_deref())?,
                "VERBOSE" => options.verbose = boolean_option(&option.name, option.value.as_deref())?,
                "COSTS" => options.costs = boolean_option(&option.name, option.value.as_deref())?,
                "BUFFERS" => {
                    options.buffers = boolean_option(&option.name, option.value.as_deref())?
                }
                "TIMING" => options.timing = boolean_option(&option.name, option.value.as_deref())?,
                "SUMMARY" => options.summary = boolean_option(&option.name, option.value.as_deref())?,
                "FORMAT" => {
                    let value = option.value.as_deref().unwrap_or("text").to_ascii_lowercase();
                    options.format = match value.as_str() {
                        "text" => ExplainFormat::Text,
                        "json" => ExplainFormat::Json,
                        "xml" => ExplainFormat::Xml,
                        "yaml" => ExplainFormat::Yaml,
                        _ => {
                            return Err(invalid_option(&format!(
                                "EXPLAIN option FORMAT requires one of TEXT, JSON, XML or YAML"
                            )));
                        }
                    };
                }
                // Accepted by PostgreSQL but with nothing to report here.
                "SETTINGS" | "WAL" | "MEMORY" | "SERIALIZE" | "GENERIC_PLAN" => {}
                other => {
                    return Err(invalid_option(&format!(
                        "unrecognized EXPLAIN option \"{}\"",
                        other.to_ascii_lowercase()
                    )));
                }
            }
        }
        Ok(options)
    }
}

fn invalid_option(message: &str) -> DbError {
    DbError::new("22023", message.to_owned())
}

fn boolean_option(name: &str, value: Option<&str>) -> Result<bool, DbError> {
    match value {
        None => Ok(true),
        Some(text) => match text.to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => Ok(true),
            "false" | "off" | "no" | "0" => Ok(false),
            _ => Err(invalid_option(&format!(
                "EXPLAIN option {name} requires a Boolean value"
            ))),
        },
    }
}

// -- rendering tree ---------------------------------------------------------

/// One rendered plan node with its optional execution metrics.
struct RenderNode {
    node_type: String,
    label: String,
    relation_name: Option<String>,
    alias: Option<String>,
    index_name: Option<String>,
    join_type: Option<String>,
    parent_relationship: Option<&'static str>,
    parallel_aware: bool,
    details: Vec<String>,
    startup_cost: f64,
    total_cost: f64,
    plan_rows: f64,
    plan_width: u32,
    metrics: Option<NodeMetrics>,
    children: Vec<RenderNode>,
}

fn join_type_name(join_type: rusty_planner::query::JoinType) -> &'static str {
    use rusty_planner::query::JoinType;
    match join_type {
        JoinType::Inner | JoinType::Cross => "Inner",
        JoinType::Left => "Left",
        JoinType::Right => "Right",
        JoinType::Full => "Full",
        JoinType::Semi => "Semi",
        JoinType::Anti => "Anti",
    }
}

fn node_metadata(plan: &Plan) -> (Option<String>, Option<String>, Option<String>, Option<String>, bool) {
    match plan {
        Plan::SeqScan(node) => (
            Some(node.relation_name.clone()),
            Some(node.alias.clone()),
            None,
            None,
            node.parallel_aware,
        ),
        Plan::IndexScan(node) => (
            Some(node.relation_name.clone()),
            Some(node.alias.clone()),
            Some(node.index_name.clone()),
            None,
            false,
        ),
        Plan::IndexOnlyScan(node) => (
            Some(node.relation_name.clone()),
            Some(node.alias.clone()),
            Some(node.index_name.clone()),
            None,
            false,
        ),
        Plan::BitmapIndexScan(node) => (
            None,
            None,
            Some(node.index_name.clone()),
            None,
            false,
        ),
        Plan::BitmapHeapScan(node) => (
            Some(node.relation_name.clone()),
            Some(node.alias.clone()),
            None,
            None,
            false,
        ),
        Plan::HashJoin(node) => (
            None,
            None,
            None,
            Some(join_type_name(node.join_type).to_owned()),
            node.parallel_aware,
        ),
        Plan::MergeJoin(node) => (
            None,
            None,
            None,
            Some(join_type_name(node.join_type).to_owned()),
            false,
        ),
        Plan::NestedLoopJoin(node) => (
            None,
            None,
            None,
            Some(join_type_name(node.join_type).to_owned()),
            false,
        ),
        _ => (None, None, None, None, false),
    }
}

fn build_node(
    plan: &Plan,
    metrics: &[NodeMetrics],
    next: &mut usize,
    relationship: Option<&'static str>,
) -> RenderNode {
    let metric = metrics.get(*next).cloned();
    *next += 1;
    let (label, details) = describe_node(plan);
    let (relation_name, alias, index_name, join_type, parallel_aware) = node_metadata(plan);
    let mut node = RenderNode {
        node_type: plan.node_name().to_owned(),
        label,
        relation_name,
        alias,
        index_name,
        join_type,
        parent_relationship: relationship,
        parallel_aware,
        details,
        startup_cost: plan.startup_cost(),
        total_cost: plan.total_cost(),
        plan_rows: plan.rows(),
        plan_width: plan.width(),
        metrics: metric,
        children: Vec::new(),
    };
    match plan {
        Plan::HashJoin(join) => {
            let probe = build_node(&join.probe, metrics, next, Some("Outer"));
            let build_plan = &join.build;
            let (build_label, _) = describe_node(build_plan);
            let hash = RenderNode {
                node_type: "Hash".to_owned(),
                label: "Hash".to_owned(),
                relation_name: None,
                alias: None,
                index_name: None,
                join_type: None,
                parent_relationship: Some("Inner"),
                parallel_aware: false,
                details: Vec::new(),
                startup_cost: build_plan.startup_cost(),
                total_cost: build_plan.total_cost(),
                plan_rows: build_plan.rows(),
                plan_width: build_plan.width(),
                metrics: None,
                children: Vec::new(),
            };
            let _ = build_label;
            let build = build_node(build_plan, metrics, next, Some("Inner"));
            node.children = vec![probe, hash, build];
        }
        _ => {
            let children = plan.children();
            let multiple = children.len() > 1;
            for (index, child) in children.into_iter().enumerate() {
                let relationship = if multiple {
                    Some(if index == 0 { "Outer" } else { "Inner" })
                } else {
                    None
                };
                node.children
                    .push(build_node(child, metrics, next, relationship));
            }
        }
    }
    node
}

fn build_tree(plan: &Plan, analyzed: Option<&AnalyzedPlan>) -> RenderNode {
    let metrics: Vec<NodeMetrics> = analyzed.map_or_else(Vec::new, |plan| plan.nodes.clone());
    let mut next = 0;
    build_node(plan, &metrics, &mut next, None)
}

// -- text -------------------------------------------------------------------

fn node_prefix(depth: usize) -> String {
    if depth == 0 {
        String::new()
    } else {
        format!("{}->  ", " ".repeat(2 + 6 * (depth - 1)))
    }
}

fn detail_indent(depth: usize) -> String {
    " ".repeat(2 + 6 * depth)
}

fn render_text_node(node: &RenderNode, depth: usize, options: &ExplainOptions, out: &mut String) {
    let prefix = node_prefix(depth);
    let mut line = format!("{prefix}{}", node.label);
    if options.costs {
        let _ = write!(
            line,
            "  (cost={:.2}..{:.2} rows={:.0} width={})",
            node.startup_cost,
            node.total_cost,
            node.plan_rows,
            node.plan_width
        );
    }
    if options.analyze
        && let Some(metrics) = &node.metrics
    {
        let total = metrics.time.as_secs_f64() * 1_000.0;
        let _ = write!(
            line,
            " (actual time=0.000..{total:.3} rows={:.2} loops=1)",
            metrics.rows
        );
    }
    let _ = writeln!(out, "{line}");
    let indent = detail_indent(depth);
    for detail in &node.details {
        let _ = writeln!(out, "{indent}{detail}");
    }
    if options.buffers
        && options.analyze
        && let Some(metrics) = &node.metrics
    {
        let _ = writeln!(
            out,
            "{indent}Buffers: shared hit={} read={} dirtied={} written={}",
            metrics.shared_hit,
            metrics.shared_read,
            metrics.shared_dirtied,
            metrics.shared_written
        );
        if metrics.temp_read > 0 || metrics.temp_written > 0 {
            let _ = writeln!(
                out,
                "{indent}Temp read={} written={}",
                metrics.temp_read, metrics.temp_written
            );
        }
    }
    for child in &node.children {
        render_text_node(child, depth + 1, options, out);
    }
}

fn render_text(out: &mut String, options: &ExplainOptions, analyzed: Option<&AnalyzedPlan>, root: &RenderNode) {
    render_text_node(root, 0, options, out);
    if !options.analyze {
        return;
    }
    if options.buffers {
        out.push_str("Planning:\n  Buffers: shared hit=0 read=0 dirtied=0 written=0\n");
    }
    if let Some(analyzed) = analyzed {
        let _ = writeln!(
            out,
            "Planning Time: {:.3} ms",
            analyzed.planning_time.as_secs_f64() * 1_000.0
        );
        let _ = writeln!(
            out,
            "Execution Time: {:.3} ms",
            analyzed.execution_time.as_secs_f64() * 1_000.0
        );
    }
}

// -- structured formats -----------------------------------------------------

/// A structured field value used by the JSON, YAML and XML renderers.
enum FieldValue {
    Text(String),
    Bool(bool),
    Int(i64),
    Float(f64),
    Array(Vec<FieldMap>),
}

/// An ordered map of fields.
struct FieldMap(Vec<(&'static str, FieldValue)>);

impl FieldMap {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, key: &'static str, value: FieldValue) {
        self.0.push((key, value));
    }
}

fn node_fields(node: &RenderNode, options: &ExplainOptions) -> FieldMap {
    let mut fields = FieldMap::new();
    fields.push("Node Type", FieldValue::Text(node.node_type.clone()));
    if let Some(relationship) = node.parent_relationship {
        fields.push(
            "Parent Relationship",
            FieldValue::Text(relationship.to_owned()),
        );
    }
    fields.push("Parallel Aware", FieldValue::Bool(node.parallel_aware));
    fields.push("Async Capable", FieldValue::Bool(false));
    if let Some(relation) = &node.relation_name {
        fields.push("Relation Name", FieldValue::Text(relation.clone()));
    }
    if let Some(alias) = &node.alias {
        fields.push("Alias", FieldValue::Text(alias.clone()));
    }
    if let Some(index) = &node.index_name {
        fields.push("Index Name", FieldValue::Text(index.clone()));
    }
    if let Some(join_type) = &node.join_type {
        fields.push("Join Type", FieldValue::Text(join_type.clone()));
    }
    if options.costs {
        fields.push("Startup Cost", FieldValue::Float(node.startup_cost));
        fields.push("Total Cost", FieldValue::Float(node.total_cost));
        fields.push("Plan Rows", FieldValue::Int(node.plan_rows.round() as i64));
        fields.push(
            "Plan Width",
            FieldValue::Int(i64::from(node.plan_width)),
        );
    }
    if options.analyze
        && let Some(metrics) = &node.metrics
    {
        let total = metrics.time.as_secs_f64() * 1_000.0;
        fields.push("Actual Startup Time", FieldValue::Float(0.0));
        fields.push("Actual Total Time", FieldValue::Float(total));
        fields.push("Actual Rows", FieldValue::Float(metrics.rows as f64));
        fields.push("Actual Loops", FieldValue::Int(1));
    }
    for detail in &node.details {
        if let Some((key, value)) = detail.split_once(": ") {
            fields.push("Detail", FieldValue::Text(format!("{key}: {value}")));
        }
    }
    if options.buffers
        && options.analyze
        && let Some(metrics) = &node.metrics
    {
        fields.push("Shared Hit Blocks", FieldValue::Int(metrics.shared_hit as i64));
        fields.push(
            "Shared Read Blocks",
            FieldValue::Int(metrics.shared_read as i64),
        );
        fields.push(
            "Shared Dirtied Blocks",
            FieldValue::Int(metrics.shared_dirtied as i64),
        );
        fields.push(
            "Shared Written Blocks",
            FieldValue::Int(metrics.shared_written as i64),
        );
        fields.push("Local Hit Blocks", FieldValue::Int(0));
        fields.push("Local Read Blocks", FieldValue::Int(0));
        fields.push("Local Dirtied Blocks", FieldValue::Int(0));
        fields.push("Local Written Blocks", FieldValue::Int(0));
        fields.push("Temp Read Blocks", FieldValue::Int(metrics.temp_read as i64));
        fields.push(
            "Temp Written Blocks",
            FieldValue::Int(metrics.temp_written as i64),
        );
    }
    if !node.children.is_empty() {
        fields.push(
            "Plans",
            FieldValue::Array(
                node.children
                    .iter()
                    .map(|child| node_fields(child, options))
                    .collect(),
            ),
        );
    }
    fields
}

fn buffer_fields() -> FieldMap {
    let mut fields = FieldMap::new();
    for key in [
        "Shared Hit Blocks",
        "Shared Read Blocks",
        "Shared Dirtied Blocks",
        "Shared Written Blocks",
        "Local Hit Blocks",
        "Local Read Blocks",
        "Local Dirtied Blocks",
        "Local Written Blocks",
        "Temp Read Blocks",
        "Temp Written Blocks",
    ] {
        fields.push(key, FieldValue::Int(0));
    }
    fields
}

fn top_fields(root: &RenderNode, options: &ExplainOptions, analyzed: Option<&AnalyzedPlan>) -> FieldMap {
    let mut fields = FieldMap::new();
    fields.push("Plan", FieldValue::Array(vec![node_fields(root, options)]));
    if options.analyze && options.buffers {
        fields.push("Planning", FieldValue::Array(vec![buffer_fields()]));
    }
    if let Some(analyzed) = analyzed {
        fields.push(
            "Planning Time",
            FieldValue::Float(analyzed.planning_time.as_secs_f64() * 1_000.0),
        );
        fields.push("Triggers", FieldValue::Array(Vec::new()));
        fields.push(
            "Execution Time",
            FieldValue::Float(analyzed.execution_time.as_secs_f64() * 1_000.0),
        );
    }
    fields
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out
}

fn render_json_fields(fields: &FieldMap, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let inner = "  ".repeat(indent + 1);
    let _ = writeln!(out, "{pad}{{");
    for (index, (key, value)) in fields.0.iter().enumerate() {
        let comma = if index + 1 == fields.0.len() { "" } else { "," };
        let _ = write!(out, "{inner}\"{}\": ", json_escape(key));
        render_json_value(value, indent + 1, out);
        let _ = writeln!(out, "{comma}");
    }
    let _ = write!(out, "{pad}}}");
}

fn render_json_value(value: &FieldValue, indent: usize, out: &mut String) {
    match value {
        FieldValue::Text(text) => {
            let _ = write!(out, "\"{}\"", json_escape(text));
        }
        FieldValue::Bool(flag) => {
            let _ = write!(out, "{flag}");
        }
        FieldValue::Int(number) => {
            let _ = write!(out, "{number}");
        }
        FieldValue::Float(number) => {
            if number.fract().abs() < f64::EPSILON {
                let _ = write!(out, "{number:.2}");
            } else {
                let _ = write!(out, "{number:.3}");
            }
        }
        FieldValue::Array(items) => {
            if items.is_empty() {
                let _ = write!(out, "[]");
                return;
            }
            let _ = writeln!(out, "[");
            for (index, item) in items.iter().enumerate() {
                render_json_fields(item, indent + 1, out);
                if index + 1 != items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            let pad = "  ".repeat(indent);
            let _ = write!(out, "{pad}]");
        }
    }
}

fn render_json(out: &mut String, fields: &FieldMap) {
    // The top-level value is an array holding one object.
    let _ = writeln!(out, "[");
    render_json_fields(fields, 1, out);
    let _ = writeln!(out);
    let _ = write!(out, "]");
}

fn yaml_scalar(value: &FieldValue) -> Option<String> {
    match value {
        FieldValue::Text(text) => Some(format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))),
        FieldValue::Bool(flag) => Some(flag.to_string()),
        FieldValue::Int(number) => Some(number.to_string()),
        FieldValue::Float(number) => {
            if number.fract().abs() < f64::EPSILON {
                Some(format!("{number:.2}"))
            } else {
                Some(format!("{number:.3}"))
            }
        }
        FieldValue::Array(_) => None,
    }
}

fn render_yaml_fields(fields: &FieldMap, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    for (key, value) in &fields.0 {
        match value {
            FieldValue::Array(items) => {
                let _ = writeln!(out, "{pad}{key}: ");
                for item in items {
                    let _ = writeln!(out, "{pad}  - ");
                    render_yaml_fields(item, indent + 2, out);
                }
            }
            other => {
                let _ = writeln!(
                    out,
                    "{pad}{key}: {}",
                    yaml_scalar(other).unwrap_or_default()
                );
            }
        }
    }
}

fn render_yaml(out: &mut String, fields: &FieldMap) {
    let _ = writeln!(out, "- ");
    render_yaml_fields(fields, 1, out);
}

fn xml_tag(key: &str) -> String {
    key.replace(' ', "-")
}

fn render_xml_fields(fields: &FieldMap, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    for (key, value) in &fields.0 {
        match value {
            FieldValue::Array(items) => {
                let tag = xml_tag(key);
                let _ = writeln!(out, "{pad}<{tag}>");
                let item_tag = tag.strip_suffix('s').unwrap_or(&tag).to_owned();
                for item in items {
                    let _ = writeln!(out, "{pad}  <{item_tag}>");
                    render_xml_fields(item, indent + 2, out);
                    let _ = writeln!(out, "{pad}  </{item_tag}>");
                }
                let _ = writeln!(out, "{pad}</{tag}>");
            }
            other => {
                let tag = xml_tag(key);
                let text = match other {
                    FieldValue::Text(text) => xml_escape(text),
                    FieldValue::Bool(flag) => flag.to_string(),
                    FieldValue::Int(number) => number.to_string(),
                    FieldValue::Float(number) => {
                        if number.fract().abs() < f64::EPSILON {
                            format!("{number:.2}")
                        } else {
                            format!("{number:.3}")
                        }
                    }
                    FieldValue::Array(_) => String::new(),
                };
                let _ = writeln!(out, "{pad}<{tag}>{text}</{tag}>");
            }
        }
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render_xml(out: &mut String, fields: &FieldMap) {
    let _ = writeln!(
        out,
        "<explain xmlns=\"http://www.postgresql.org/2009/explain\">"
    );
    let _ = writeln!(out, "  <Query>");
    render_xml_fields(fields, 2, out);
    let _ = writeln!(out, "  </Query>");
    let _ = write!(out, "</explain>");
}

/// Renders a plan in the requested format.
pub(crate) fn render(
    plan: &Plan,
    analyzed: Option<&AnalyzedPlan>,
    options: &ExplainOptions,
) -> String {
    let root = build_tree(plan, analyzed);
    let mut out = String::new();
    match options.format {
        ExplainFormat::Text => render_text(&mut out, options, analyzed, &root),
        ExplainFormat::Json => render_json(&mut out, &top_fields(&root, options, analyzed)),
        ExplainFormat::Yaml => render_yaml(&mut out, &top_fields(&root, options, analyzed)),
        ExplainFormat::Xml => render_xml(&mut out, &top_fields(&root, options, analyzed)),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ExplainFormat, ExplainOptions, render};
    use rusty_planner::Planner;

    fn plan(sql: &str) -> rusty_planner::plan::Plan {
        let statement = rusty_sql::parse_sql(sql).unwrap().remove(0);
        let catalog = rusty_catalog::Catalog::bootstrap().unwrap();
        let planner = Planner::new(&catalog);
        planner.plan(&statement).unwrap()
    }

    #[test]
    fn text_output_has_costs_and_no_actuals_without_analyze() {
        let plan = plan("SELECT 1");
        let text = render(&plan, None, &ExplainOptions::default());
        assert!(text.contains("(cost="));
        assert!(!text.contains("actual time"));
    }

    #[test]
    fn json_output_is_structured() {
        let plan = plan("SELECT 1");
        let options = ExplainOptions {
            format: ExplainFormat::Json,
            ..ExplainOptions::default()
        };
        let text = render(&plan, None, &options);
        assert!(text.starts_with("[\n"));
        assert!(text.contains("\"Plan\": ["));
        assert!(text.contains("\"Node Type\": \"Result\""));
        assert!(text.trim_end().ends_with(']'));
    }

    #[test]
    fn costs_off_removes_cost_fields() {
        let plan = plan("SELECT 1");
        let options = ExplainOptions {
            costs: false,
            format: ExplainFormat::Json,
            ..ExplainOptions::default()
        };
        let text = render(&plan, None, &options);
        assert!(!text.contains("Startup Cost"));
    }
}
