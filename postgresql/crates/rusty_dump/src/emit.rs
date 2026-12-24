//! Turns a [`Catalog`] and table data into restore-ordered dump records.

use std::io::Write;

use crate::DumpError;
use crate::archive::{Archive, ArchiveEntry, ArchiveMeta, DataBlock, EntryKind, Record, Section};
use crate::catalog::{
    Catalog, Constraint, ConstraintKind, Database, ExtraObject, FunctionKind, Identity, Relation,
    RelationKind, ServerFlavor, TypeKind,
};
use crate::copy;
use crate::discover::TableData;
use crate::quote::{comment_statement, qualified_name, quote_grantee, quote_ident, quote_literal};

/// Options that control what a dump contains and how it is rendered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderOptions {
    /// Dump schema definitions only.
    pub schema_only: bool,
    /// Dump data only.
    pub data_only: bool,
    /// Use `INSERT` instead of `COPY`.
    pub inserts: bool,
    /// Use `INSERT` with a column list.
    pub column_inserts: bool,
    /// Add `ON CONFLICT DO NOTHING` to inserts.
    pub on_conflict_do_nothing: bool,
    /// Rows per multi-row `INSERT`; `None` writes one row per statement.
    pub rows_per_insert: Option<usize>,
    /// Leave out owner changes.
    pub no_owner: bool,
    /// Leave out privilege changes.
    pub no_acl: bool,
    /// Emit drop statements before creating objects.
    pub clean: bool,
    /// Add `IF EXISTS` to drop statements.
    pub if_exists: bool,
    /// Emit `CREATE DATABASE` and `\connect`.
    pub create: bool,
    /// Restrict the dump to these tables, views or sequences.
    pub tables: Vec<String>,
    /// Restrict the dump to these schemas.
    pub schemas: Vec<String>,
    /// Exclude these tables.
    pub exclude_tables: Vec<String>,
    /// Exclude data for these tables while keeping their definitions.
    pub exclude_table_data: Vec<String>,
    /// Exclude these schemas.
    pub exclude_schemas: Vec<String>,
    /// Leave out security labels.
    pub no_security_labels: bool,
    /// Filter-file rules applied during planning.
    pub filter_rules: Vec<crate::filter::FilterRule>,
    /// Quote every identifier emitted by this crate.
    ///
    /// Generated identifiers are always quoted; this flag is accepted for
    /// compatibility and makes the intent explicit.
    pub quote_all_identifiers: bool,
    /// Encoding written into the header; defaults to the database encoding.
    pub encoding: Option<String>,
}

/// A fully ordered dump.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dump {
    /// The source database.
    pub database: Database,
    /// Encoding written into the header.
    pub encoding: String,
    /// Session setup SQL.
    pub header: String,
    /// Catalog entries and data blocks in restore order.
    pub records: Vec<Record>,
}

impl Dump {
    /// Converts the dump into the custom archive representation.
    pub fn to_archive(&self) -> Archive {
        Archive {
            meta: ArchiveMeta {
                database: self.database.name.clone(),
                encoding: self.encoding.clone(),
                header: self.header.clone(),
                owner: self.database.owner.clone(),
                acl: self.database.acl.clone(),
                comment: self.database.comment.clone().unwrap_or_default(),
            },
            records: self.records.clone(),
        }
    }
}

/// Whether a schema-qualified name matches any of the `--table` filters.
///
/// A filter matches when it equals `schema.name`, equals the bare name, or is
/// a suffix of the qualified name. Double quotes in filters and names are
/// ignored, so `-t public.users`, `-t users` and `-t '"public"."users"'` are
/// equivalent.
pub fn matches_table(filters: &[String], schema: &str, name: &str) -> bool {
    text_matches(filters, &format!("{schema}.{name}"))
}

/// Whether a relation matches both `--table` and `--schema` filters.
pub fn matches_selection(tables: &[String], schemas: &[String], schema: &str, name: &str) -> bool {
    matches_table(tables, schema, name) && schema_matches(schemas, &format!("{schema}.{name}"))
}

/// Whether a schema-qualified (possibly quoted) name matches the filters.
///
/// This is [`matches_table`] for callers that already hold a qualified name,
/// such as a data block read back from an archive.
pub fn qualified_matches(filters: &[String], qualified: &str) -> bool {
    text_matches(filters, qualified)
}

/// Whether a relation passes inclusion and exclusion filters.
pub fn matches_selection_full(
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
    schema: &str,
    name: &str,
) -> bool {
    let qualified = format!("{schema}.{name}");
    matches_selection(tables, schemas, schema, name)
        && (exclude_tables.is_empty() || !text_matches(exclude_tables, &qualified))
        && (exclude_schemas.is_empty() || !schema_matches(exclude_schemas, &qualified))
}

/// Whether a qualified name passes inclusion and exclusion filters.
pub fn qualified_selected_full(
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
    qualified: &str,
) -> bool {
    (tables.is_empty() || qualified_matches(tables, qualified))
        && (schemas.is_empty() || schema_matches(schemas, qualified))
        && (exclude_tables.is_empty() || !qualified_matches(exclude_tables, qualified))
        && (exclude_schemas.is_empty() || !schema_matches(exclude_schemas, qualified))
}

/// Whether an entry is excluded by `--exclude-table` or `--exclude-schema`.
pub fn entry_excluded(
    entry: &ArchiveEntry,
    exclude_tables: &[String],
    exclude_schemas: &[String],
) -> bool {
    let mut candidates = Vec::new();
    if let Some(table) = &entry.table {
        candidates.push(table.as_str());
    }
    candidates.push(entry.name.as_str());
    (!exclude_tables.is_empty()
        && candidates
            .iter()
            .any(|candidate| text_matches(exclude_tables, candidate)))
        || (!exclude_schemas.is_empty()
            && candidates
                .iter()
                .any(|candidate| schema_matches(exclude_schemas, candidate)))
}

/// Whether an entry passes inclusion and exclusion filters.
pub fn entry_selected_all(
    entry: &ArchiveEntry,
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
) -> bool {
    entry_selected_in(entry, tables, schemas)
        && !entry_excluded(entry, exclude_tables, exclude_schemas)
}

fn text_matches(filters: &[String], text: &str) -> bool {
    if filters.is_empty() {
        return true;
    }
    let text = text.replace('"', "");
    filters.iter().any(|filter| {
        let filter = filter.replace('"', "");
        filter == text || text.ends_with(&format!(".{filter}"))
    })
}

/// Whether a qualified name's schema part matches any of the `--schema`
/// filters.
pub fn schema_matches(filters: &[String], qualified: &str) -> bool {
    if filters.is_empty() {
        return true;
    }
    let text = qualified.replace('"', "");
    let schema = text.split('.').next().unwrap_or("");
    filters
        .iter()
        .any(|filter| filter.replace('"', "") == schema)
}

/// Whether an archive entry passes the `--table` filters.
///
/// Entries attached to a table follow the table selection. Standalone entries
/// match by name, and schemas, extensions and types are always kept so a
/// filtered restore still has the support objects it needs.
pub fn entry_selected(entry: &ArchiveEntry, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    if let Some(table) = &entry.table {
        if text_matches(filters, table) {
            return true;
        }
    }
    if text_matches(filters, &entry.name) {
        return true;
    }
    matches!(
        entry.kind,
        EntryKind::Schema | EntryKind::Extension | EntryKind::Type
    )
}

/// Whether an archive entry passes both `--table` and `--schema` filters.
pub fn entry_selected_in(entry: &ArchiveEntry, tables: &[String], schemas: &[String]) -> bool {
    if !entry_selected(entry, tables) {
        return false;
    }
    if schemas.is_empty() {
        return true;
    }
    if entry.kind == EntryKind::Extension {
        return true;
    }
    entry
        .table
        .as_deref()
        .into_iter()
        .chain(std::iter::once(entry.name.as_str()))
        .any(|candidate| schema_matches(schemas, candidate))
}

/// Checks that every `--table` and `--schema` filter matched something.
///
/// # Errors
///
/// Returns a `42P01`-style [`DumpError::SqlState`] naming each unmatched
/// pattern.
pub fn check_strict_names(
    plan: &DumpPlan,
    tables: &[String],
    schemas: &[String],
) -> Result<(), DumpError> {
    check_strict_names_ex(plan, tables, schemas, &[], &[], &[])
}

/// Checks that every include and exclude pattern matched something.
///
/// # Errors
///
/// Returns a `42P01`-style [`DumpError::SqlState`] naming each unmatched
/// pattern.
pub fn check_strict_names_ex(
    plan: &DumpPlan,
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
    exclude_table_data: &[String],
) -> Result<(), DumpError> {
    let mut candidates = Vec::new();
    let mut data_candidates = Vec::new();
    for entry in &plan.pre_data {
        entry_candidates(entry, &mut candidates);
        if entry.kind == EntryKind::Table {
            if let Some(table) = &entry.table {
                data_candidates.push(table.clone());
            }
        }
    }
    for item in &plan.data {
        match item {
            DataItem::Table(spec) => {
                candidates.push(spec.qualified.clone());
                data_candidates.push(spec.qualified.clone());
            }
            DataItem::Sql(entry) => entry_candidates(entry, &mut candidates),
        }
    }
    for entry in &plan.post_data {
        entry_candidates(entry, &mut candidates);
    }
    check_candidates_ex(
        &candidates,
        &data_candidates,
        tables,
        schemas,
        exclude_tables,
        exclude_schemas,
        exclude_table_data,
    )
}

/// Checks strict names against an archive's TOC.
///
/// # Errors
///
/// Returns a `42P01`-style [`DumpError::SqlState`] naming each unmatched
/// pattern.
pub fn check_strict_names_archive(
    archive: &Archive,
    tables: &[String],
    schemas: &[String],
) -> Result<(), DumpError> {
    check_strict_names_archive_ex(archive, tables, schemas, &[], &[], &[])
}

/// Checks include and exclude patterns against an archive's TOC.
///
/// # Errors
///
/// Returns a `42P01`-style [`DumpError::SqlState`] naming each unmatched
/// pattern.
pub fn check_strict_names_archive_ex(
    archive: &Archive,
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
    exclude_table_data: &[String],
) -> Result<(), DumpError> {
    let mut candidates = Vec::new();
    let mut data_candidates = Vec::new();
    for record in &archive.records {
        match record {
            Record::Entry(entry) => entry_candidates(entry, &mut candidates),
            Record::Data(block) => {
                candidates.push(block.table.clone());
                data_candidates.push(block.table.clone());
            }
        }
    }
    check_candidates_ex(
        &candidates,
        &data_candidates,
        tables,
        schemas,
        exclude_tables,
        exclude_schemas,
        exclude_table_data,
    )
}

fn entry_candidates(entry: &ArchiveEntry, out: &mut Vec<String>) {
    if let Some(table) = &entry.table {
        out.push(table.clone());
    }
    out.push(entry.name.clone());
}

#[allow(clippy::too_many_arguments)]
fn check_candidates_ex(
    candidates: &[String],
    data_candidates: &[String],
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
    exclude_table_data: &[String],
) -> Result<(), DumpError> {
    let mut missing = Vec::new();
    for table in tables {
        if !candidates
            .iter()
            .any(|candidate| text_matches(std::slice::from_ref(table), candidate))
        {
            missing.push(format!("table pattern {table:?}"));
        }
    }
    for schema in schemas {
        if !candidates
            .iter()
            .any(|candidate| schema_matches(std::slice::from_ref(schema), candidate))
        {
            missing.push(format!("schema pattern {schema:?}"));
        }
    }
    for table in exclude_tables {
        if !candidates
            .iter()
            .any(|candidate| text_matches(std::slice::from_ref(table), candidate))
        {
            missing.push(format!("exclude table pattern {table:?}"));
        }
    }
    for schema in exclude_schemas {
        if !candidates
            .iter()
            .any(|candidate| schema_matches(std::slice::from_ref(schema), candidate))
        {
            missing.push(format!("exclude schema pattern {schema:?}"));
        }
    }
    for table in exclude_table_data {
        if !data_candidates
            .iter()
            .any(|candidate| text_matches(std::slice::from_ref(table), candidate))
        {
            missing.push(format!("exclude table data pattern {table:?}"));
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(DumpError::SqlState {
            code: "42P01",
            message: format!("no matching objects were found for {}", missing.join(", ")),
        })
    }
}

/// Applies filter-file rules on top of the command-line selection.
pub fn entry_selected_filtered(
    entry: &ArchiveEntry,
    tables: &[String],
    schemas: &[String],
    exclude_tables: &[String],
    exclude_schemas: &[String],
    rules: &[crate::filter::FilterRule],
    database: &str,
) -> bool {
    use crate::filter::{FilterObject, rule_decision};

    if !entry_selected_all(entry, tables, schemas, exclude_tables, exclude_schemas) {
        return false;
    }
    let (mut schema, _) = entry
        .table
        .as_deref()
        .map(name_parts)
        .unwrap_or_else(|| name_parts(&entry.name));
    if entry.kind == EntryKind::Schema {
        schema = entry.name.trim_matches('"').to_owned();
    }
    if entry.kind != EntryKind::Extension
        && rule_decision(rules, FilterObject::Schema, database, &schema, "") == Some(false)
    {
        return false;
    }
    if entry.kind == EntryKind::Function {
        let display = entry.name.split('(').next().unwrap_or(&entry.name);
        let (function_schema, function_name) = name_parts(display);
        if rule_decision(
            rules,
            FilterObject::Function,
            database,
            &function_schema,
            &function_name,
        ) == Some(false)
        {
            return false;
        }
    }
    if let Some(table) = &entry.table {
        let (table_schema, table_name) = name_parts(table);
        if rule_decision(
            rules,
            FilterObject::Table,
            database,
            &table_schema,
            &table_name,
        ) == Some(false)
        {
            return false;
        }
    }
    true
}

fn name_parts(text: &str) -> (String, String) {
    let parts = crate::filter::split_qualified(text);
    let first = parts
        .first()
        .map(|part| part.trim_matches('"').to_owned())
        .unwrap_or_default();
    match parts.get(1) {
        Some(second) => (first, second.trim_matches('"').to_owned()),
        None => (String::new(), first),
    }
}

/// One table's data extraction plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataSpec {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Quoted, schema-qualified table name.
    pub qualified: String,
    /// Column names in copy order.
    pub columns: Vec<String>,
    /// `SELECT` used for `INSERT` modes.
    pub select_sql: String,
    /// `COPY (SELECT ...) TO STDOUT` used for COPY mode.
    pub copy_sql: String,
    /// `COPY table (columns) FROM stdin;` written before the data.
    pub copy_header: String,
}

/// One item in the data section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataItem {
    /// Rows of one table, produced on demand.
    Table(DataSpec),
    /// A data-section SQL entry such as a sequence value or a refresh.
    Sql(ArchiveEntry),
}

/// A dump split into restore sections without any table data attached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DumpPlan {
    /// Archive metadata.
    pub meta: ArchiveMeta,
    /// Definitions that come before data.
    pub pre_data: Vec<ArchiveEntry>,
    /// Data and data-section SQL in restore order.
    pub data: Vec<DataItem>,
    /// Objects that come after data.
    pub post_data: Vec<ArchiveEntry>,
}

impl DumpPlan {
    /// Entries that can be dropped, in reverse restore order.
    pub fn drops(&self, if_exists: bool) -> Vec<&ArchiveEntry> {
        let mut entries: Vec<&ArchiveEntry> = self.pre_data.iter().collect();
        entries.extend(self.data.iter().filter_map(|item| match item {
            DataItem::Sql(entry) => Some(entry),
            DataItem::Table(_) => None,
        }));
        entries.extend(self.post_data.iter());
        entries.reverse();
        entries
            .into_iter()
            .filter(|entry| {
                if if_exists {
                    entry.drop_if_exists.is_some()
                } else {
                    entry.drop.is_some()
                }
            })
            .collect()
    }

    /// Converts the plan into an archive with data placeholders.
    ///
    /// Data items become empty data blocks that keep the table name, COPY
    /// statement and restore position. Directory and tar formats fill the
    /// payloads from separate data files.
    pub fn to_archive(&self) -> Archive {
        let mut records = Vec::new();
        records.extend(self.pre_data.iter().cloned().map(Record::Entry));
        for item in &self.data {
            match item {
                DataItem::Table(spec) => records.push(Record::Data(DataBlock {
                    table: spec.qualified.clone(),
                    sql: spec.copy_header.clone(),
                    rows: 0,
                    data: Vec::new(),
                })),
                DataItem::Sql(entry) => records.push(Record::Entry(entry.clone())),
            }
        }
        records.extend(self.post_data.iter().cloned().map(Record::Entry));
        Archive {
            meta: self.meta.clone(),
            records,
        }
    }
}

/// Builds a sectioned dump plan without reading table data.
pub fn plan_dump(catalog: &Catalog, options: &RenderOptions) -> DumpPlan {
    let encoding = options
        .encoding
        .clone()
        .unwrap_or_else(|| catalog.database.encoding.clone());
    let mut builder = Builder {
        options,
        tables: expand_table_filters(catalog, &options.tables),
        schemas: options.schemas.clone(),
        exclude_tables: options.exclude_tables.clone(),
        exclude_schemas: options.exclude_schemas.clone(),
        exclude_table_data: options.exclude_table_data.clone(),
        filter_rules: options.filter_rules.clone(),
        database: catalog.database.name.clone(),
        section: Section::PreData,
        items: Vec::new(),
    };

    if !options.data_only {
        plan_schemas(&mut builder, catalog);
        plan_extensions(&mut builder, catalog);
        builder.extras(&catalog.extras, Section::PreData);
        plan_types(&mut builder, catalog);
        plan_functions(&mut builder, catalog);
        plan_sequences(&mut builder, catalog);
        plan_relations(&mut builder, catalog);
        plan_sequence_ownership(&mut builder, catalog);
        plan_large_objects(&mut builder, catalog);
    }

    if !options.schema_only {
        builder.section = Section::Data;
        plan_data(&mut builder, catalog);
        plan_large_object_data(&mut builder, catalog);
    }

    if !options.data_only {
        builder.section = Section::PostData;
        plan_indexes(&mut builder, catalog);
        plan_constraints(&mut builder, catalog);
        plan_triggers(&mut builder, catalog);
        builder.extras(&catalog.extras, Section::PostData);
        plan_row_security(&mut builder, catalog);
    }

    let mut plan = DumpPlan {
        meta: ArchiveMeta {
            database: catalog.database.name.clone(),
            encoding: encoding.clone(),
            header: header_sql(&encoding),
            owner: catalog.database.owner.clone(),
            acl: catalog.database.acl.clone(),
            comment: catalog.database.comment.clone().unwrap_or_default(),
        },
        ..DumpPlan::default()
    };
    for item in builder.items {
        match item {
            PlanItem::Entry(entry) => match entry.section {
                Section::PreData => plan.pre_data.push(entry),
                Section::Data => plan.data.push(DataItem::Sql(entry)),
                Section::PostData => plan.post_data.push(entry),
            },
            PlanItem::Table(spec) => plan.data.push(DataItem::Table(spec)),
        }
    }
    plan
}

/// Builds the ordered record list for a dump from already-read table data.
pub fn plan(catalog: &Catalog, data: &[TableData], options: &RenderOptions) -> Dump {
    let plan = plan_dump(catalog, options);
    let mut records = Vec::new();
    records.extend(plan.pre_data.iter().cloned().map(Record::Entry));
    for item in &plan.data {
        match item {
            DataItem::Table(spec) => {
                let Some(table_data) = data
                    .iter()
                    .find(|entry| entry.schema == spec.schema && entry.table == spec.table)
                else {
                    continue;
                };
                if let Some(block) = data_block(table_data, options) {
                    records.push(Record::Data(block));
                }
            }
            DataItem::Sql(entry) => records.push(Record::Entry(entry.clone())),
        }
    }
    records.extend(plan.post_data.iter().cloned().map(Record::Entry));
    Dump {
        database: catalog.database.clone(),
        encoding: plan.meta.encoding.clone(),
        header: plan.meta.header.clone(),
        records,
    }
}

/// Renders a dump as plain SQL.
///
/// # Errors
///
/// Returns an error if `out` fails.
pub fn write_plain<W: Write>(
    out: &mut W,
    dump: &Dump,
    options: &RenderOptions,
) -> Result<(), DumpError> {
    if options.create && !options.data_only {
        write_database(out, dump, options)?;
        out.write_all(dump.header.as_bytes())?;
    } else {
        out.write_all(dump.header.as_bytes())?;
        if options.clean {
            write_drops(out, dump, options.if_exists)?;
        }
    }
    for record in &dump.records {
        write_record(out, record, options)?;
    }
    Ok(())
}

fn write_database<W: Write>(
    out: &mut W,
    dump: &Dump,
    options: &RenderOptions,
) -> Result<(), DumpError> {
    let quoted = quote_ident(&dump.database.name);
    if options.clean {
        if options.if_exists {
            writeln!(out, "DROP DATABASE IF EXISTS {quoted};")?;
        } else {
            writeln!(out, "DROP DATABASE {quoted};")?;
        }
    }
    writeln!(
        out,
        "CREATE DATABASE {quoted} WITH TEMPLATE = template0 ENCODING = {};",
        quote_literal(&dump.encoding)
    )?;
    if !options.no_owner && !dump.database.owner.is_empty() {
        writeln!(
            out,
            "ALTER DATABASE {quoted} OWNER TO {};",
            quote_ident(&dump.database.owner)
        )?;
    }
    if let Some(comment) = &dump.database.comment {
        out.write_all(comment_statement(&format!("DATABASE {quoted}"), comment).as_bytes())?;
    }
    if !options.no_acl {
        write_database_acl(out, &quoted, &dump.database.acl)?;
    }
    writeln!(out, "\\connect {quoted}")?;
    Ok(())
}

/// Writes `REVOKE`/`GRANT` statements for a database ACL.
///
/// # Errors
///
/// Returns an error if `out` fails.
pub fn write_database_acl<W: Write>(
    out: &mut W,
    database: &str,
    acl: &[String],
) -> Result<(), DumpError> {
    write_acl(out, "DATABASE", database, acl, DATABASE_PRIVILEGES)
}

fn write_drops<W: Write>(out: &mut W, dump: &Dump, if_exists: bool) -> Result<(), DumpError> {
    for record in dump.records.iter().rev() {
        let Record::Entry(entry) = record else {
            continue;
        };
        let drop = if if_exists {
            entry.drop_if_exists.as_ref()
        } else {
            entry.drop.as_ref()
        };
        if let Some(drop) = drop {
            out.write_all(drop.as_bytes())?;
        }
    }
    Ok(())
}

fn write_record<W: Write>(
    out: &mut W,
    record: &Record,
    options: &RenderOptions,
) -> Result<(), DumpError> {
    match record {
        Record::Entry(entry) => out.write_all(entry.sql.as_bytes())?,
        Record::Data(block) => {
            if options.schema_only {
                return Ok(());
            }
            if block.sql.is_empty() {
                out.write_all(&block.data)?;
            } else {
                out.write_all(block.sql.as_bytes())?;
                out.write_all(&block.data)?;
                if !block.data.is_empty() && !block.data.ends_with(b"\n") {
                    out.write_all(b"\n")?;
                }
                out.write_all(b"\\.\n")?;
            }
        }
    }
    Ok(())
}

fn header_sql(encoding: &str) -> String {
    format!(
        "--\n-- PostgreSQL database dump\n--\n\n\
         SET statement_timeout = 0;\n\
         SET client_encoding = {};\n\
         SET standard_conforming_strings = on;\n\
         SET search_path = '';\n\
         SET client_min_messages = warning;\n\n",
        quote_literal(encoding)
    )
}

/// Orders relations so that partition parents come before their partitions
/// and views follow tables in creation (OID) order.
fn relation_order(catalog: &Catalog) -> Vec<&Relation> {
    let mut tables: Vec<&Relation> = catalog
        .relations
        .iter()
        .filter(|relation| relation.is_table())
        .collect();
    tables.sort_by(|left, right| {
        partition_depth(catalog, left)
            .cmp(&partition_depth(catalog, right))
            .then_with(|| (&left.schema, &left.name).cmp(&(&right.schema, &right.name)))
    });
    let mut views: Vec<&Relation> = catalog
        .relations
        .iter()
        .filter(|relation| !relation.is_table())
        .collect();
    views.sort_by_key(|relation| relation.oid);
    tables.extend(views);
    tables
}

fn partition_depth(catalog: &Catalog, relation: &Relation) -> usize {
    let mut depth = 0;
    let mut current = relation;
    while let Some(parent) = &current.partition_parent {
        let Some(next) = catalog
            .relations
            .iter()
            .find(|candidate| &candidate.qualified_name() == parent)
        else {
            break;
        };
        depth += 1;
        if depth > catalog.relations.len() {
            break;
        }
        current = next;
    }
    depth
}

/// Adds the ancestors of a selected partition to the filters, so a dump of a
/// partition also contains the parent it is attached to.
fn expand_table_filters(catalog: &Catalog, filters: &[String]) -> Vec<String> {
    let mut expanded = filters.to_vec();
    if expanded.is_empty() {
        return expanded;
    }
    loop {
        let mut changed = false;
        for relation in &catalog.relations {
            if !matches_table(&expanded, &relation.schema, &relation.name) {
                continue;
            }
            if let Some(parent) = &relation.partition_parent {
                if !expanded.iter().any(|filter| filter == parent) {
                    expanded.push(parent.clone());
                    changed = true;
                }
            }
        }
        if !changed {
            return expanded;
        }
    }
}

enum PlanItem {
    Entry(ArchiveEntry),
    Table(DataSpec),
}

struct Builder<'a> {
    options: &'a RenderOptions,
    tables: Vec<String>,
    schemas: Vec<String>,
    exclude_tables: Vec<String>,
    exclude_schemas: Vec<String>,
    exclude_table_data: Vec<String>,
    filter_rules: Vec<crate::filter::FilterRule>,
    database: String,
    section: Section,
    items: Vec<PlanItem>,
}

impl Builder<'_> {
    fn entry(
        &mut self,
        kind: EntryKind,
        name: impl Into<String>,
        table: Option<String>,
        sql: String,
    ) {
        let entry = ArchiveEntry {
            kind,
            section: self.section,
            name: name.into(),
            table,
            sql,
            drop: None,
            drop_if_exists: None,
        };
        if entry_selected_filtered(
            &entry,
            &self.tables,
            &self.schemas,
            &self.exclude_tables,
            &self.exclude_schemas,
            &self.filter_rules,
            &self.database,
        ) {
            self.items.push(PlanItem::Entry(entry));
        }
    }

    fn entry_with_drop(
        &mut self,
        kind: EntryKind,
        name: impl Into<String>,
        table: Option<String>,
        sql: String,
        drop: (String, String),
    ) {
        let entry = ArchiveEntry {
            kind,
            section: self.section,
            name: name.into(),
            table,
            sql,
            drop: Some(drop.0),
            drop_if_exists: Some(drop.1),
        };
        if entry_selected_filtered(
            &entry,
            &self.tables,
            &self.schemas,
            &self.exclude_tables,
            &self.exclude_schemas,
            &self.filter_rules,
            &self.database,
        ) {
            self.items.push(PlanItem::Entry(entry));
        }
    }

    fn owner(
        &mut self,
        object_type: &str,
        object: &str,
        role: &str,
        table: Option<String>,
        display: &str,
    ) {
        if self.options.no_owner || role.is_empty() {
            return;
        }
        let sql = format!(
            "ALTER {object_type} {object} OWNER TO {};\n",
            quote_ident(role)
        );
        self.entry(EntryKind::Owner, display.to_owned(), table, sql);
    }

    fn comment(&mut self, target: &str, text: Option<&str>, table: Option<String>, display: &str) {
        let Some(text) = text else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.entry(
            EntryKind::Comment,
            display.to_owned(),
            table,
            comment_statement(target, text),
        );
    }

    fn acl(
        &mut self,
        object_type: &str,
        object: &str,
        acl: &[String],
        table: Option<String>,
        privileges: &[(char, &'static str)],
    ) {
        if self.options.no_acl || acl.is_empty() {
            return;
        }
        let mut sql = format!("REVOKE ALL ON {object_type} {object} FROM PUBLIC;\n");
        for item in acl {
            let Some((grantee, names, grant_option)) = acl_grants(item, privileges) else {
                continue;
            };
            sql.push_str(&format!(
                "GRANT {} ON {object_type} {object} TO {}{};\n",
                names.join(", "),
                quote_grantee(&grantee),
                if grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                }
            ));
        }
        self.entry(EntryKind::Acl, object.to_owned(), table, sql);
    }

    fn table(&mut self, spec: DataSpec) {
        self.items.push(PlanItem::Table(spec));
    }

    fn extra(&mut self, extra: &ExtraObject) {
        if self.options.no_security_labels && extra.kind == EntryKind::SecurityLabel {
            return;
        }
        let entry = ArchiveEntry {
            kind: extra.kind,
            section: extra.section,
            name: extra.name.clone(),
            table: extra.table.clone(),
            sql: extra.sql.clone(),
            drop: extra.drop.clone(),
            drop_if_exists: extra.drop_if_exists.clone(),
        };
        if entry_selected_filtered(
            &entry,
            &self.tables,
            &self.schemas,
            &self.exclude_tables,
            &self.exclude_schemas,
            &self.filter_rules,
            &self.database,
        ) {
            self.items.push(PlanItem::Entry(entry));
        }
    }

    fn extras(&mut self, extras: &[ExtraObject], section: Section) {
        for extra in extras.iter().filter(|extra| extra.section == section) {
            self.extra(extra);
        }
    }
}

fn acl_grants(
    item: &str,
    privileges: &[(char, &'static str)],
) -> Option<(String, Vec<&'static str>, bool)> {
    let (grantee, rest) = item.split_once('=')?;
    let (letters, _grantor) = rest.split_once('/')?;
    let mut names = Vec::new();
    let mut grant_option = false;
    for letter in letters.chars() {
        if letter == '*' {
            grant_option = true;
            continue;
        }
        if let Some((_, name)) = privileges
            .iter()
            .find(|(candidate, _)| *candidate == letter)
        {
            if !names.contains(name) {
                names.push(*name);
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    Some((grantee.to_owned(), names, grant_option))
}

fn write_acl<W: Write>(
    out: &mut W,
    object_type: &str,
    object: &str,
    acl: &[String],
    privileges: &[(char, &'static str)],
) -> Result<(), DumpError> {
    if acl.is_empty() {
        return Ok(());
    }
    writeln!(out, "REVOKE ALL ON {object_type} {object} FROM PUBLIC;")?;
    for item in acl {
        let Some((grantee, names, grant_option)) = acl_grants(item, privileges) else {
            continue;
        };
        writeln!(
            out,
            "GRANT {} ON {object_type} {object} TO {}{};",
            names.join(", "),
            quote_grantee(&grantee),
            if grant_option {
                " WITH GRANT OPTION"
            } else {
                ""
            }
        )?;
    }
    Ok(())
}

const TABLE_PRIVILEGES: &[(char, &str)] = &[
    ('r', "SELECT"),
    ('a', "INSERT"),
    ('w', "UPDATE"),
    ('d', "DELETE"),
    ('D', "TRUNCATE"),
    ('x', "REFERENCES"),
    ('t', "TRIGGER"),
    ('m', "MAINTAIN"),
];
const COLUMN_PRIVILEGES: &[(char, &str)] = &[
    ('r', "SELECT"),
    ('a', "INSERT"),
    ('w', "UPDATE"),
    ('x', "REFERENCES"),
];
const SEQUENCE_PRIVILEGES: &[(char, &str)] = &[('r', "SELECT"), ('w', "UPDATE"), ('U', "USAGE")];
const SCHEMA_PRIVILEGES: &[(char, &str)] = &[('U', "USAGE"), ('C', "CREATE")];
const DATABASE_PRIVILEGES: &[(char, &str)] =
    &[('C', "CREATE"), ('c', "CONNECT"), ('T', "TEMPORARY")];
const FUNCTION_PRIVILEGES: &[(char, &str)] = &[('X', "EXECUTE")];
const TYPE_PRIVILEGES: &[(char, &str)] = &[('U', "USAGE")];
const LARGE_OBJECT_PRIVILEGES: &[(char, &str)] = &[('r', "SELECT"), ('w', "UPDATE")];

fn plan_schemas(builder: &mut Builder<'_>, catalog: &Catalog) {
    for schema in &catalog.schemas {
        let quoted = quote_ident(&schema.name);
        if schema.name != "public" {
            builder.entry_with_drop(
                EntryKind::Schema,
                quoted.clone(),
                None,
                format!("CREATE SCHEMA {quoted};\n"),
                (
                    format!("DROP SCHEMA {quoted};\n"),
                    format!("DROP SCHEMA IF EXISTS {quoted};\n"),
                ),
            );
        }
        builder.owner("SCHEMA", &quoted, &schema.owner, None, &quoted);
        builder.comment(
            &format!("SCHEMA {quoted}"),
            schema.comment.as_deref(),
            None,
            &quoted,
        );
        builder.acl("SCHEMA", &quoted, &schema.acl, None, SCHEMA_PRIVILEGES);
    }
}

fn plan_extensions(builder: &mut Builder<'_>, catalog: &Catalog) {
    for extension in &catalog.extensions {
        let quoted = quote_ident(&extension.name);
        let sql = if extension.schema.is_empty() {
            format!("CREATE EXTENSION IF NOT EXISTS {quoted};\n")
        } else {
            format!(
                "CREATE EXTENSION IF NOT EXISTS {quoted} WITH SCHEMA {};\n",
                quote_ident(&extension.schema)
            )
        };
        builder.entry_with_drop(
            EntryKind::Extension,
            quoted.clone(),
            None,
            sql,
            (
                format!("DROP EXTENSION {quoted};\n"),
                format!("DROP EXTENSION IF EXISTS {quoted};\n"),
            ),
        );
        builder.comment(
            &format!("EXTENSION {quoted}"),
            extension.comment.as_deref(),
            None,
            &quoted,
        );
    }
}

fn plan_types(builder: &mut Builder<'_>, catalog: &Catalog) {
    for entry in &catalog.types {
        let quoted = qualified_name(&entry.schema, &entry.name);
        let (create, drop_keyword) = match &entry.kind {
            TypeKind::Enum(labels) => {
                let labels = labels
                    .iter()
                    .map(|label| quote_literal(label))
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    format!("CREATE TYPE {quoted} AS ENUM ({labels});\n"),
                    "TYPE",
                )
            }
            TypeKind::Composite(fields) => {
                let fields = fields
                    .iter()
                    .map(|field| format!("{} {}", quote_ident(&field.name), field.type_name))
                    .collect::<Vec<_>>()
                    .join(", ");
                (format!("CREATE TYPE {quoted} AS ({fields});\n"), "TYPE")
            }
            TypeKind::Domain(domain) => {
                let mut sql = format!("CREATE DOMAIN {quoted} AS {}", domain.base_type);
                if let Some(default) = &domain.default {
                    sql.push_str(&format!(" DEFAULT {default}"));
                }
                if domain.not_null {
                    sql.push_str(" NOT NULL");
                }
                for constraint in &domain.constraints {
                    sql.push_str(&format!(
                        "\n    CONSTRAINT {} {}",
                        quote_ident(&constraint.name),
                        constraint.definition.trim().trim_end_matches(';')
                    ));
                }
                sql.push_str(";\n");
                (sql, "DOMAIN")
            }
        };
        builder.entry_with_drop(
            EntryKind::Type,
            quoted.clone(),
            None,
            create,
            (
                format!("DROP {drop_keyword} {quoted};\n"),
                format!("DROP {drop_keyword} IF EXISTS {quoted};\n"),
            ),
        );
        builder.owner(drop_keyword, &quoted, &entry.owner, None, &quoted);
        builder.comment(
            &format!("{drop_keyword} {quoted}"),
            entry.comment.as_deref(),
            None,
            &quoted,
        );
        builder.acl("TYPE", &quoted, &entry.acl, None, TYPE_PRIVILEGES);
        if let TypeKind::Domain(domain) = &entry.kind {
            for constraint in &domain.constraints {
                builder.comment(
                    &format!(
                        "CONSTRAINT {} ON DOMAIN {quoted}",
                        quote_ident(&constraint.name)
                    ),
                    constraint.comment.as_deref(),
                    None,
                    &format!("{} ON {quoted}", quote_ident(&constraint.name)),
                );
            }
        }
    }
}

fn plan_functions(builder: &mut Builder<'_>, catalog: &Catalog) {
    for function in &catalog.functions {
        let signature = function.signature();
        let keyword = match function.kind {
            FunctionKind::Function => "FUNCTION",
            FunctionKind::Procedure => "PROCEDURE",
        };
        builder.entry_with_drop(
            EntryKind::Function,
            signature.clone(),
            None,
            ensure_semicolon(&function.definition),
            (
                format!("DROP {keyword} {signature};\n"),
                format!("DROP {keyword} IF EXISTS {signature};\n"),
            ),
        );
        builder.owner(keyword, &signature, &function.owner, None, &signature);
        builder.comment(
            &format!("{keyword} {signature}"),
            function.comment.as_deref(),
            None,
            &signature,
        );
        builder.acl(
            "FUNCTION",
            &signature,
            &function.acl,
            None,
            FUNCTION_PRIVILEGES,
        );
    }
}

fn plan_sequences(builder: &mut Builder<'_>, catalog: &Catalog) {
    for sequence in &catalog.sequences {
        if sequence.identity {
            continue;
        }
        let quoted = sequence.qualified_name();
        let owner_table = sequence
            .owned_by
            .as_ref()
            .map(|owned| qualified_name(&owned.schema, &owned.table));
        let parameters = &sequence.parameters;
        let mut sql = format!("CREATE SEQUENCE {quoted}");
        if sequence.parameters_known {
            sql.push('\n');
            sql.push_str(&format!("    START WITH {}\n", parameters.start));
            sql.push_str(&format!("    INCREMENT BY {}\n", parameters.increment));
            sql.push_str(&format!("    MINVALUE {}\n", parameters.min));
            sql.push_str(&format!("    MAXVALUE {}\n", parameters.max));
            sql.push_str(&format!("    CACHE {}\n", parameters.cache));
            sql.push_str(if parameters.cycle {
                "    CYCLE;\n"
            } else {
                "    NO CYCLE;\n"
            });
        } else {
            sql.push_str(";\n");
        }
        builder.entry_with_drop(
            EntryKind::Sequence,
            quoted.clone(),
            owner_table.clone(),
            sql,
            (
                format!("DROP SEQUENCE {quoted};\n"),
                format!("DROP SEQUENCE IF EXISTS {quoted};\n"),
            ),
        );
        builder.owner(
            "SEQUENCE",
            &quoted,
            &sequence.owner,
            owner_table.clone(),
            &quoted,
        );
        builder.comment(
            &format!("SEQUENCE {quoted}"),
            sequence.comment.as_deref(),
            owner_table.clone(),
            &quoted,
        );
        builder.acl(
            "SEQUENCE",
            &quoted,
            &sequence.acl,
            owner_table,
            SEQUENCE_PRIVILEGES,
        );
    }
}

fn plan_relations(builder: &mut Builder<'_>, catalog: &Catalog) {
    for relation in relation_order(catalog) {
        match relation.kind {
            RelationKind::Table | RelationKind::PartitionedTable | RelationKind::ForeignTable => {
                if !relation.extension_config {
                    plan_table(builder, relation);
                }
            }
            RelationKind::View | RelationKind::MaterializedView => {
                plan_view(builder, relation);
            }
        }
    }
}

fn plan_table(builder: &mut Builder<'_>, relation: &Relation) {
    let quoted = relation.qualified_name();
    let sql = table_definition(relation);
    let (drop_keyword, object_type) = match relation.kind {
        RelationKind::ForeignTable => ("FOREIGN TABLE", "FOREIGN TABLE"),
        _ => ("TABLE", "TABLE"),
    };
    builder.entry_with_drop(
        EntryKind::Table,
        quoted.clone(),
        Some(quoted.clone()),
        sql,
        (
            format!("DROP {drop_keyword} {quoted};\n"),
            format!("DROP {drop_keyword} IF EXISTS {quoted};\n"),
        ),
    );
    builder.owner(
        object_type,
        &quoted,
        &relation.owner,
        Some(quoted.clone()),
        &quoted,
    );
    let comment_type = if relation.kind == RelationKind::ForeignTable {
        "FOREIGN TABLE"
    } else {
        "TABLE"
    };
    builder.comment(
        &format!("{comment_type} {quoted}"),
        relation.comment.as_deref(),
        Some(quoted.clone()),
        &quoted,
    );
    builder.acl(
        "TABLE",
        &quoted,
        &relation.acl,
        Some(quoted.clone()),
        TABLE_PRIVILEGES,
    );
    for column in &relation.columns {
        if !column.acl.is_empty() {
            plan_column_acl(builder, &quoted, &column.name, &column.acl);
        }
        builder.comment(
            &format!("COLUMN {quoted}.{}", quote_ident(&column.name)),
            column.comment.as_deref(),
            Some(quoted.clone()),
            &format!("{quoted}.{}", quote_ident(&column.name)),
        );
    }
}

fn plan_column_acl(builder: &mut Builder<'_>, table: &str, column: &str, acl: &[String]) {
    if builder.options.no_acl {
        return;
    }
    let name = quote_ident(column);
    let mut sql = format!("REVOKE ALL ({name}) ON TABLE {table} FROM PUBLIC;\n");
    for item in acl {
        let Some((grantee, names, grant_option)) = acl_grants(item, COLUMN_PRIVILEGES) else {
            continue;
        };
        sql.push_str(&format!(
            "GRANT {} ({name}) ON TABLE {table} TO {}{};\n",
            names.join(", "),
            quote_grantee(&grantee),
            if grant_option {
                " WITH GRANT OPTION"
            } else {
                ""
            }
        ));
    }
    builder.entry(
        EntryKind::ColumnAcl,
        format!("{table}.{name}"),
        Some(table.to_owned()),
        sql,
    );
}

fn table_definition(relation: &Relation) -> String {
    let quoted = relation.qualified_name();
    if let Some(parent) = &relation.partition_parent {
        let mut sql = format!("CREATE TABLE {quoted} PARTITION OF {parent}");
        if let Some(bound) = &relation.partition_bound {
            sql.push(' ');
            sql.push_str(bound);
        }
        if let Some(key) = &relation.partition_key {
            sql.push_str(&format!(" PARTITION BY {key}"));
        }
        sql.push_str(";\n");
        return sql;
    }

    let mut sql = if relation.kind == RelationKind::ForeignTable {
        format!("CREATE FOREIGN TABLE {quoted} (\n")
    } else {
        format!("CREATE TABLE {quoted} (\n")
    };
    for (index, column) in relation.columns.iter().enumerate() {
        sql.push_str("    ");
        sql.push_str(&column_definition(column));
        if index + 1 < relation.columns.len() {
            sql.push(',');
        }
        sql.push('\n');
    }
    sql.push(')');
    if relation.kind == RelationKind::ForeignTable {
        if let Some(server) = &relation.foreign_server {
            sql.push_str(&format!(" SERVER {}", quote_ident(server)));
        }
    } else if let Some(key) = &relation.partition_key {
        sql.push_str(&format!(" PARTITION BY {key}"));
    }
    sql.push_str(";\n");
    sql
}

fn column_definition(column: &crate::catalog::Column) -> String {
    let mut sql = format!("{} {}", quote_ident(&column.name), column.type_name);
    match column.identity {
        Identity::Always => sql.push_str(" GENERATED ALWAYS AS IDENTITY"),
        Identity::ByDefault => sql.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
        Identity::None => {
            if let Some(generated) = &column.generated {
                sql.push_str(&format!(" GENERATED ALWAYS AS ({generated}) STORED"));
            } else if let Some(default) = &column.default {
                sql.push_str(&format!(" DEFAULT {default}"));
            }
        }
    }
    if column.not_null && column.identity == Identity::None {
        sql.push_str(" NOT NULL");
    }
    sql
}

fn plan_view(builder: &mut Builder<'_>, relation: &Relation) {
    let quoted = relation.qualified_name();
    let definition = relation
        .definition
        .as_deref()
        .unwrap_or("")
        .trim()
        .trim_end_matches(';')
        .trim_end();
    if definition.is_empty() {
        builder.entry(
            EntryKind::Other,
            quoted.clone(),
            Some(quoted.clone()),
            format!("-- view {quoted} has no stored definition\n"),
        );
        return;
    }
    let (create, object_type) = match relation.kind {
        RelationKind::MaterializedView => (
            format!("CREATE MATERIALIZED VIEW {quoted} AS\n{definition}\n  WITH NO DATA;\n"),
            "MATERIALIZED VIEW",
        ),
        _ => (format!("CREATE VIEW {quoted} AS\n{definition};\n"), "VIEW"),
    };
    builder.entry_with_drop(
        match relation.kind {
            RelationKind::MaterializedView => EntryKind::MaterializedView,
            _ => EntryKind::View,
        },
        quoted.clone(),
        Some(quoted.clone()),
        create,
        (
            format!("DROP {object_type} {quoted};\n"),
            format!("DROP {object_type} IF EXISTS {quoted};\n"),
        ),
    );
    builder.owner(
        object_type,
        &quoted,
        &relation.owner,
        Some(quoted.clone()),
        &quoted,
    );
    builder.comment(
        &format!("{object_type} {quoted}"),
        relation.comment.as_deref(),
        Some(quoted.clone()),
        &quoted,
    );
    builder.acl(
        "TABLE",
        &quoted,
        &relation.acl,
        Some(quoted.clone()),
        TABLE_PRIVILEGES,
    );
    for column in &relation.columns {
        if !column.acl.is_empty() {
            plan_column_acl(builder, &quoted, &column.name, &column.acl);
        }
        builder.comment(
            &format!("COLUMN {quoted}.{}", quote_ident(&column.name)),
            column.comment.as_deref(),
            Some(quoted.clone()),
            &format!("{quoted}.{}", quote_ident(&column.name)),
        );
    }
}

fn plan_sequence_ownership(builder: &mut Builder<'_>, catalog: &Catalog) {
    for sequence in &catalog.sequences {
        if sequence.identity {
            continue;
        }
        let Some(owned) = &sequence.owned_by else {
            continue;
        };
        let table = qualified_name(&owned.schema, &owned.table);
        let sql = format!(
            "ALTER SEQUENCE {} OWNED BY {table}.{};\n",
            sequence.qualified_name(),
            quote_ident(&owned.column)
        );
        builder.entry(
            EntryKind::SequenceOwner,
            sequence.qualified_name(),
            Some(table),
            sql,
        );
    }
}

fn plan_large_objects(builder: &mut Builder<'_>, catalog: &Catalog) {
    for object in &catalog.large_objects {
        let oid = object.oid;
        let display = format!("LARGE OBJECT {oid}");
        builder.entry_with_drop(
            EntryKind::LargeObject,
            display.clone(),
            None,
            format!("SELECT pg_catalog.lo_create('{oid}');\n"),
            (
                format!("SELECT pg_catalog.lo_unlink({oid});\n"),
                format!("SELECT pg_catalog.lo_unlink({oid});\n"),
            ),
        );
        builder.owner(
            "LARGE OBJECT",
            &oid.to_string(),
            &object.owner,
            None,
            &display,
        );
        builder.comment(
            &display,
            object.comment.as_deref(),
            None,
            &display,
        );
        builder.acl(
            "LARGE OBJECT",
            &oid.to_string(),
            &object.acl,
            None,
            LARGE_OBJECT_PRIVILEGES,
        );
    }
}

fn plan_large_object_data(builder: &mut Builder<'_>, catalog: &Catalog) {
    for object in &catalog.large_objects {
        if object.data.is_empty() {
            continue;
        }
        let oid = object.oid;
        let mut sql = format!(
            "BEGIN;\nSELECT pg_catalog.lo_open('{oid}', 131072);\n"
        );
        const CHUNK: usize = 64 * 1024;
        for chunk in object.data.chunks(CHUNK) {
            let hex: String = chunk.iter().map(|byte| format!("{byte:02x}")).collect();
            sql.push_str(&format!(
                "SELECT pg_catalog.lowrite(0, {});\n",
                quote_literal(&format!("\\x{hex}"))
            ));
        }
        sql.push_str("SELECT pg_catalog.lo_close(0);\nCOMMIT;\n");
        builder.entry(
            EntryKind::LargeObjectData,
            format!("LARGE OBJECT DATA {oid}"),
            None,
            sql,
        );
    }
}

fn plan_row_security(builder: &mut Builder<'_>, catalog: &Catalog) {
    for relation in &catalog.relations {
        if !relation.row_security && !relation.force_row_security {
            continue;
        }
        let table = relation.qualified_name();
        let mut sql = String::new();
        if relation.row_security {
            sql.push_str(&format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY;\n"));
        }
        if relation.force_row_security {
            sql.push_str(&format!("ALTER TABLE {table} FORCE ROW LEVEL SECURITY;\n"));
        }
        builder.entry(
            EntryKind::Other,
            format!("ROW SECURITY {table}"),
            Some(table),
            sql,
        );
    }
}

fn plan_data(builder: &mut Builder<'_>, catalog: &Catalog) {
    for relation in relation_order(catalog) {
        if !matches_selection_full(
            &builder.tables,
            &builder.schemas,
            &builder.exclude_tables,
            &builder.exclude_schemas,
            &relation.schema,
            &relation.name,
        ) {
            continue;
        }
        if !builder.exclude_table_data.is_empty()
            && text_matches(&builder.exclude_table_data, &relation.qualified_name())
        {
            continue;
        }
        let database = builder.database.as_str();
        if crate::filter::rule_decision(
            &builder.filter_rules,
            crate::filter::FilterObject::Schema,
            database,
            &relation.schema,
            "",
        ) == Some(false)
        {
            continue;
        }
        if crate::filter::rule_decision(
            &builder.filter_rules,
            crate::filter::FilterObject::Table,
            database,
            &relation.schema,
            &relation.name,
        ) == Some(false)
        {
            continue;
        }
        if crate::filter::rule_decision(
            &builder.filter_rules,
            crate::filter::FilterObject::TableData,
            database,
            &relation.schema,
            &relation.name,
        ) == Some(false)
        {
            continue;
        }
        if relation.kind == RelationKind::MaterializedView {
            let quoted = relation.qualified_name();
            builder.entry(
                EntryKind::Refresh,
                quoted.clone(),
                Some(quoted.clone()),
                format!("REFRESH MATERIALIZED VIEW {quoted};\n"),
            );
            continue;
        }
        if !relation.has_data() {
            continue;
        }
        if let Some(spec) = data_spec(relation, catalog.flavor) {
            builder.table(spec);
        }
    }
    for sequence in &catalog.sequences {
        let Some(last_value) = sequence.last_value else {
            continue;
        };
        let table = sequence
            .owned_by
            .as_ref()
            .map(|owned| qualified_name(&owned.schema, &owned.table));
        if let Some(table) = &table {
            if !builder.exclude_table_data.is_empty()
                && text_matches(&builder.exclude_table_data, table)
            {
                continue;
            }
            let (schema, name) = name_parts(table);
            if crate::filter::rule_decision(
                &builder.filter_rules,
                crate::filter::FilterObject::TableData,
                &builder.database,
                &schema,
                &name,
            ) == Some(false)
            {
                continue;
            }
        }
        let quoted = sequence.qualified_name();
        let sql = format!(
            "SELECT pg_catalog.setval({}, {}, {});\n",
            quote_literal(&quoted),
            last_value,
            sequence.is_called
        );
        builder.entry(
            EntryKind::SequenceValue,
            format!("SEQUENCE VALUE {quoted}"),
            table,
            sql,
        );
    }
}

fn data_spec(relation: &Relation, flavor: ServerFlavor) -> Option<DataSpec> {
    let columns: Vec<String> = relation
        .columns
        .iter()
        .filter(|column| column.insertable())
        .map(|column| column.name.clone())
        .collect();
    if columns.is_empty() {
        return None;
    }
    let quoted = columns
        .iter()
        .map(|column| quote_ident(column))
        .collect::<Vec<_>>();
    let qualified = relation.qualified_name();
    let from = if relation.kind == RelationKind::MaterializedView || flavor == ServerFlavor::Rusty {
        qualified.clone()
    } else {
        format!("ONLY {qualified}")
    };
    let select_sql = format!("SELECT {} FROM {from}", quoted.join(", "));
    let copy_sql = if flavor == ServerFlavor::Rusty {
        format!(
            "COPY {} ({}) TO STDOUT",
            relation.qualified_name(),
            quoted.join(", ")
        )
    } else {
        format!("COPY ({select_sql}) TO STDOUT")
    };
    Some(DataSpec {
        schema: relation.schema.clone(),
        table: relation.name.clone(),
        qualified,
        columns,
        copy_sql,
        copy_header: format!(
            "COPY {} ({}) FROM stdin;\n",
            relation.qualified_name(),
            quoted.join(", ")
        ),
        select_sql,
    })
}

fn data_block(table: &TableData, options: &RenderOptions) -> Option<DataBlock> {
    let qualified = table.qualified_name();
    let columns = table
        .columns
        .iter()
        .map(|column| quote_ident(column))
        .collect::<Vec<_>>();
    let inserts = options.inserts || options.column_inserts;
    let mut data = Vec::new();
    let mut rows = 0u64;
    let rows_per_insert = options.rows_per_insert.unwrap_or(1).max(1);
    for chunk in table.rows.chunks(rows_per_insert) {
        if inserts {
            copy::write_insert_rows(
                &mut data,
                &qualified,
                options.column_inserts.then_some(columns.as_slice()),
                chunk,
                &table.type_oids,
                options.on_conflict_do_nothing,
            );
        } else {
            for row in chunk {
                copy::write_copy_row(&mut data, row);
            }
        }
        rows += chunk.len() as u64;
    }
    if inserts {
        if rows == 0 {
            return None;
        }
        Some(DataBlock {
            table: qualified,
            sql: String::new(),
            rows,
            data,
        })
    } else {
        Some(DataBlock {
            table: qualified,
            sql: format!(
                "COPY {} ({}) FROM stdin;\n",
                table.qualified_name(),
                columns.join(", ")
            ),
            rows,
            data,
        })
    }
}

fn plan_indexes(builder: &mut Builder<'_>, catalog: &Catalog) {
    for relation in relation_order(catalog) {
        let table = relation.qualified_name();
        for index in &relation.indexes {
            let index_name = qualified_name(&relation.schema, &index.name);
            builder.entry_with_drop(
                EntryKind::Index,
                index_name.clone(),
                Some(table.clone()),
                ensure_semicolon(&index_definition(&index.definition)),
                (
                    format!("DROP INDEX {index_name};\n"),
                    format!("DROP INDEX IF EXISTS {index_name};\n"),
                ),
            );
            builder.comment(
                &format!("INDEX {index_name}"),
                index.comment.as_deref(),
                Some(table.clone()),
                &index_name,
            );
        }
    }
}

fn plan_constraints(builder: &mut Builder<'_>, catalog: &Catalog) {
    let mut constraints: Vec<(&Relation, &Constraint)> = Vec::new();
    for relation in relation_order(catalog) {
        for constraint in &relation.constraints {
            constraints.push((relation, constraint));
        }
    }
    constraints.sort_by(|(left_relation, left), (right_relation, right)| {
        constraint_priority(left.kind)
            .cmp(&constraint_priority(right.kind))
            .then_with(|| {
                (&left_relation.schema, &left_relation.name, &left.name).cmp(&(
                    &right_relation.schema,
                    &right_relation.name,
                    &right.name,
                ))
            })
    });
    for (relation, constraint) in constraints {
        let table = relation.qualified_name();
        let name = quote_ident(&constraint.name);
        builder.entry_with_drop(
            EntryKind::Constraint,
            format!("{name} ON {table}"),
            Some(table.clone()),
            format!(
                "ALTER TABLE ONLY {table} ADD CONSTRAINT {name} {};\n",
                constraint.definition.trim().trim_end_matches(';')
            ),
            (
                format!("ALTER TABLE ONLY {table} DROP CONSTRAINT {name};\n"),
                format!("ALTER TABLE ONLY {table} DROP CONSTRAINT IF EXISTS {name};\n"),
            ),
        );
        builder.comment(
            &format!("CONSTRAINT {name} ON {table}"),
            constraint.comment.as_deref(),
            Some(table.clone()),
            &format!("{name} ON {table}"),
        );
    }
}

fn constraint_priority(kind: ConstraintKind) -> u8 {
    match kind {
        ConstraintKind::PrimaryKey => 0,
        ConstraintKind::Unique => 1,
        ConstraintKind::Check => 2,
        ConstraintKind::Exclusion => 3,
        ConstraintKind::ForeignKey => 4,
    }
}

fn plan_triggers(builder: &mut Builder<'_>, catalog: &Catalog) {
    for trigger in &catalog.triggers {
        let table = trigger.table_name();
        let name = quote_ident(&trigger.name);
        builder.entry_with_drop(
            EntryKind::Trigger,
            format!("{name} ON {table}"),
            Some(table.clone()),
            ensure_semicolon(&trigger.definition),
            (
                format!("DROP TRIGGER {name} ON {table};\n"),
                format!("DROP TRIGGER IF EXISTS {name} ON {table};\n"),
            ),
        );
        builder.comment(
            &format!("TRIGGER {name} ON {table}"),
            trigger.comment.as_deref(),
            Some(table.clone()),
            &format!("{name} ON {table}"),
        );
    }
}

/// Removes `ONLY` from an index definition.
///
/// `pg_get_indexdef` renders an index on a partitioned table as
/// `... ON ONLY table ...`. Creating it without `ONLY` rebuilds the matching
/// indexes on every partition, which is what a restore needs because attached
/// child indexes are not dumped separately.
fn index_definition(definition: &str) -> String {
    definition.replacen(" ON ONLY ", " ON ", 1)
}

fn ensure_semicolon(sql: &str) -> String {
    let trimmed = sql.trim_end();
    if trimmed.ends_with(';') {
        format!("{trimmed}\n")
    } else {
        format!("{trimmed};\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        Column, Constraint, Index, Relation, Sequence, SequenceParameters, Trigger, Type,
    };

    fn table(schema: &str, name: &str, oid: u32) -> Relation {
        Relation {
            oid,
            schema: schema.to_owned(),
            name: name.to_owned(),
            owner: "owner".to_owned(),
            kind: RelationKind::Table,
            columns: vec![Column {
                name: "id".to_owned(),
                type_name: "integer".to_owned(),
                not_null: true,
                ..Column::default()
            }],
            ..Relation::default()
        }
    }

    fn fixture() -> Catalog {
        let mut parent = table("public", "parent", 3);
        parent.kind = RelationKind::PartitionedTable;
        parent.partition_key = Some("RANGE (id)".to_owned());
        let mut child = table("public", "child", 4);
        child.partition_parent = Some("\"public\".\"parent\"".to_owned());
        child.partition_bound = Some("FOR VALUES FROM (1) TO (10)".to_owned());
        child.indexes.push(Index {
            name: "child_id_idx".to_owned(),
            definition: "CREATE INDEX child_id_idx ON public.child USING btree (id)".to_owned(),
            comment: Some("an index".to_owned()),
            owner: "owner".to_owned(),
        });
        child.constraints.push(Constraint {
            name: "child_pkey".to_owned(),
            kind: ConstraintKind::PrimaryKey,
            definition: "PRIMARY KEY (id)".to_owned(),
            ..Constraint::default()
        });
        Catalog {
            database: Database {
                name: "app".to_owned(),
                encoding: "UTF8".to_owned(),
                owner: "owner".to_owned(),
                acl: vec!["owner=CTc/owner".to_owned()],
                ..Database::default()
            },
            schemas: vec![crate::catalog::Schema {
                name: "public".to_owned(),
                owner: "owner".to_owned(),
                ..Default::default()
            }],
            types: vec![Type {
                oid: 2,
                schema: "public".to_owned(),
                name: "mood".to_owned(),
                owner: "owner".to_owned(),
                kind: TypeKind::Enum(vec!["happy".to_owned(), "sad".to_owned()]),
                ..Type::default()
            }],
            sequences: vec![Sequence {
                oid: 5,
                schema: "public".to_owned(),
                name: "child_id_seq".to_owned(),
                owner: "owner".to_owned(),
                parameters: SequenceParameters {
                    start: 1,
                    increment: 1,
                    min: 1,
                    max: 100,
                    cache: 1,
                    cycle: false,
                },
                last_value: Some(7),
                is_called: true,
                owned_by: Some(crate::catalog::OwnedBy {
                    schema: "public".to_owned(),
                    table: "child".to_owned(),
                    column: "id".to_owned(),
                }),
                ..Sequence::default()
            }],
            relations: vec![child, parent, {
                let mut view = table("public", "summary", 6);
                view.kind = RelationKind::MaterializedView;
                view.definition = Some("SELECT 1 AS x".to_owned());
                view
            }],
            triggers: vec![Trigger {
                schema: "public".to_owned(),
                table: "child".to_owned(),
                name: "child_trigger".to_owned(),
                definition:
                    "CREATE TRIGGER child_trigger BEFORE INSERT ON public.child FOR EACH ROW EXECUTE FUNCTION public.f()"
                        .to_owned(),
                ..Trigger::default()
            }],
            ..Catalog::default()
        }
    }

    fn data() -> Vec<TableData> {
        vec![TableData {
            schema: "public".to_owned(),
            table: "child".to_owned(),
            columns: vec!["id".to_owned()],
            type_oids: vec![23],
            rows: vec![vec![Some(b"1".to_vec())], vec![Some(b"2".to_vec())]],
        }]
    }

    fn planned(options: RenderOptions) -> String {
        let dump = plan(&fixture(), &data(), &options);
        let mut out = Vec::new();
        write_plain(&mut out, &dump, &options).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn partitioned_index_only_is_removed() {
        assert_eq!(
            index_definition("CREATE INDEX i ON ONLY public.t USING btree (a)"),
            "CREATE INDEX i ON public.t USING btree (a)"
        );
        assert_eq!(
            index_definition("CREATE INDEX i ON public.t USING btree (a)"),
            "CREATE INDEX i ON public.t USING btree (a)"
        );
    }

    #[test]
    fn extras_are_placed_in_their_sections() {
        let mut catalog = fixture();
        catalog.extras = vec![
            ExtraObject {
                kind: EntryKind::ForeignServer,
                section: Section::PreData,
                name: "\"srv\"".to_owned(),
                table: None,
                sql: "CREATE SERVER \"srv\" FOREIGN DATA WRAPPER \"fdw\";\n".to_owned(),
                drop: Some("DROP SERVER \"srv\";\n".to_owned()),
                drop_if_exists: Some("DROP SERVER IF EXISTS \"srv\";\n".to_owned()),
            },
            ExtraObject {
                kind: EntryKind::Policy,
                section: Section::PostData,
                name: "\"p\" ON \"public\".\"child\"".to_owned(),
                table: Some("\"public\".\"child\"".to_owned()),
                sql: "CREATE POLICY \"p\" ON \"public\".\"child\";\n".to_owned(),
                drop: Some("DROP POLICY \"p\" ON \"public\".\"child\";\n".to_owned()),
                drop_if_exists: Some(
                    "DROP POLICY IF EXISTS \"p\" ON \"public\".\"child\";\n".to_owned(),
                ),
            },
        ];
        let options = RenderOptions::default();
        let planned = plan_dump(&catalog, &options);
        assert!(
            planned
                .pre_data
                .iter()
                .any(|entry| entry.kind == EntryKind::ForeignServer)
        );
        assert!(
            planned
                .post_data
                .iter()
                .any(|entry| entry.kind == EntryKind::Policy)
        );

        let dump = plan(&catalog, &data(), &options);
        let mut out = Vec::new();
        write_plain(&mut out, &dump, &options).unwrap();
        let sql = String::from_utf8(out).unwrap();
        let server = sql.find("CREATE SERVER").unwrap();
        let table = sql.find("CREATE TABLE \"public\".\"parent\"").unwrap();
        let trigger = sql.find("CREATE TRIGGER child_trigger").unwrap();
        let policy = sql.find("CREATE POLICY").unwrap();
        assert!(server < table);
        assert!(trigger < policy);
    }

    #[test]
    fn extension_config_tables_dump_data_only() {
        let mut catalog = fixture();
        let mut config = table("public", "ext_config", 7);
        config.extension_config = true;
        catalog.relations.push(config);
        let data = vec![TableData {
            schema: "public".to_owned(),
            table: "ext_config".to_owned(),
            columns: vec!["id".to_owned()],
            type_oids: vec![23],
            rows: vec![vec![Some(b"1".to_vec())]],
        }];
        let options = RenderOptions::default();
        let dump = plan(&catalog, &data, &options);
        let mut out = Vec::new();
        write_plain(&mut out, &dump, &options).unwrap();
        let sql = String::from_utf8(out).unwrap();
        assert!(!sql.contains("CREATE TABLE \"public\".\"ext_config\""));
        assert!(sql.contains("COPY \"public\".\"ext_config\" (\"id\") FROM stdin;"));
    }

    #[test]
    fn column_acls_are_emitted() {
        let mut catalog = fixture();
        let child = catalog
            .relations
            .iter_mut()
            .find(|relation| relation.name == "child")
            .unwrap();
        child.columns[0].acl = vec!["alice=r/owner".to_owned()];
        let options = RenderOptions::default();
        let dump = plan(&catalog, &data(), &options);
        let mut out = Vec::new();
        write_plain(&mut out, &dump, &options).unwrap();
        let sql = String::from_utf8(out).unwrap();
        assert!(sql.contains("REVOKE ALL (\"id\") ON TABLE \"public\".\"child\" FROM PUBLIC;"));
        assert!(sql.contains("GRANT SELECT (\"id\") ON TABLE \"public\".\"child\" TO \"alice\";"));
    }

    #[test]
    fn strict_names_report_unmatched_patterns() {
        let plan = plan_dump(&fixture(), &RenderOptions::default());
        assert!(check_strict_names(&plan, &["child".to_owned()], &[]).is_ok());
        assert!(check_strict_names(&plan, &[], &["public".to_owned()]).is_ok());
        let error = check_strict_names(&plan, &["missing".to_owned()], &[])
            .expect_err("missing table must fail");
        assert!(matches!(error, DumpError::SqlState { code: "42P01", .. }));
        assert!(error.to_string().contains("missing"));
        let error = check_strict_names(&plan, &[], &["nope".to_owned()])
            .expect_err("missing schema must fail");
        assert!(error.to_string().contains("schema pattern"));
    }

    #[test]
    fn schema_filter_keeps_relations_in_that_schema() {
        let sql = planned(RenderOptions {
            schemas: vec!["public".to_owned()],
            ..RenderOptions::default()
        });
        assert!(sql.contains("CREATE TABLE \"public\".\"child\""));
        let sql = planned(RenderOptions {
            schemas: vec!["other".to_owned()],
            ..RenderOptions::default()
        });
        assert!(!sql.contains("CREATE TABLE \"public\".\"child\""));
    }

    #[test]
    fn exclude_table_and_schema_filters() {
        let sql = planned(RenderOptions {
            exclude_tables: vec!["child".to_owned()],
            ..RenderOptions::default()
        });
        assert!(!sql.contains("CREATE TABLE \"public\".\"child\""));
        assert!(sql.contains("CREATE TABLE \"public\".\"parent\""));

        let sql = planned(RenderOptions {
            exclude_schemas: vec!["public".to_owned()],
            ..RenderOptions::default()
        });
        assert!(!sql.contains("CREATE TABLE \"public\"."));

        let sql = planned(RenderOptions {
            exclude_table_data: vec!["child".to_owned()],
            ..RenderOptions::default()
        });
        assert!(sql.contains("CREATE TABLE \"public\".\"child\""));
        assert!(!sql.contains("COPY \"public\".\"child\""));
    }

    #[test]
    fn strict_names_checks_exclude_patterns() {
        let plan = plan_dump(&fixture(), &RenderOptions::default());
        let error = check_strict_names_ex(&plan, &[], &[], &["missing".to_owned()], &[], &[])
            .expect_err("missing exclude table must fail");
        assert!(error.to_string().contains("exclude table pattern"));
        let error = check_strict_names_ex(&plan, &[], &[], &[], &[], &["missing".to_owned()])
            .expect_err("missing exclude table data must fail");
        assert!(error.to_string().contains("exclude table data pattern"));
        assert!(check_strict_names_ex(&plan, &[], &[], &["child".to_owned()], &[], &[]).is_ok());
    }

    #[test]
    fn security_labels_can_be_suppressed() {
        let mut catalog = fixture();
        catalog.extras = vec![ExtraObject {
            kind: EntryKind::SecurityLabel,
            section: Section::PostData,
            name: "TABLE \"public\".\"child\"".to_owned(),
            table: Some("\"public\".\"child\"".to_owned()),
            sql: "SECURITY LABEL FOR selinux ON TABLE \"public\".\"child\" IS 'x';\n".to_owned(),
            ..ExtraObject::default()
        }];
        let options = RenderOptions {
            no_security_labels: true,
            ..RenderOptions::default()
        };
        let dump = plan(&catalog, &data(), &options);
        let mut out = Vec::new();
        write_plain(&mut out, &dump, &options).unwrap();
        assert!(!String::from_utf8(out).unwrap().contains("SECURITY LABEL"));
    }

    #[test]
    fn filter_rules_reach_the_plan_and_listing() {
        let rules = crate::filter::FilterFile::parse("include table parent\n")
            .unwrap()
            .rules;
        let options = RenderOptions {
            filter_rules: rules,
            ..RenderOptions::default()
        };
        let plan = plan_dump(&fixture(), &options);
        let archive = plan.to_archive();
        let mut out = Vec::new();
        crate::restore::write_listing(&mut out, &archive).unwrap();
        let listing = String::from_utf8(out).unwrap();
        assert!(listing.contains("\"public\".\"parent\""));
        assert!(!listing.contains("\"public\".\"child\""));
    }

    #[test]
    fn filter_file_and_cli_patterns_intersect() {
        let rules = crate::filter::FilterFile::parse("include table parent\n")
            .unwrap()
            .rules;
        let options = RenderOptions {
            filter_rules: rules,
            tables: vec!["summary".to_owned()],
            ..RenderOptions::default()
        };
        let sql = planned(options);
        assert!(!sql.contains("CREATE TABLE \"public\".\"parent\""));
        assert!(!sql.contains("CREATE TABLE \"public\".\"child\""));
        assert!(!sql.contains("CREATE MATERIALIZED VIEW \"public\".\"summary\""));
    }

    #[test]
    fn quote_all_identifiers_keeps_quoted_names() {
        let sql = planned(RenderOptions {
            quote_all_identifiers: true,
            ..RenderOptions::default()
        });
        assert!(sql.contains("CREATE TABLE \"public\".\"child\""));
        assert!(sql.contains("COPY \"public\".\"child\" (\"id\") FROM stdin;"));
    }

    #[test]
    fn parent_table_precedes_partition() {
        let sql = planned(RenderOptions::default());
        let parent = sql.find("CREATE TABLE \"public\".\"parent\"").unwrap();
        let child = sql
            .find("CREATE TABLE \"public\".\"child\" PARTITION OF")
            .unwrap();
        assert!(parent < child);
    }

    #[test]
    fn type_precedes_table_and_data_precedes_index() {
        let sql = planned(RenderOptions::default());
        let type_at = sql.find("CREATE TYPE \"public\".\"mood\"").unwrap();
        let table_at = sql.find("CREATE TABLE \"public\".\"parent\"").unwrap();
        let data_at = sql.find("COPY \"public\".\"child\"").unwrap();
        let index_at = sql.find("CREATE INDEX child_id_idx").unwrap();
        let constraint_at = sql.find("ADD CONSTRAINT \"child_pkey\"").unwrap();
        let trigger_at = sql.find("CREATE TRIGGER child_trigger").unwrap();
        let refresh_at = sql
            .find("REFRESH MATERIALIZED VIEW \"public\".\"summary\";")
            .unwrap();
        assert!(type_at < table_at);
        assert!(table_at < data_at);
        assert!(data_at < index_at);
        assert!(data_at < constraint_at);
        assert!(data_at < refresh_at);
        assert!(constraint_at < trigger_at);
    }

    #[test]
    fn sequence_value_follows_data() {
        let sql = planned(RenderOptions::default());
        let data_at = sql.find("COPY \"public\".\"child\"").unwrap();
        let setval_at = sql.find("setval").unwrap();
        assert!(data_at < setval_at);
        assert!(sql.contains("SELECT pg_catalog.setval('\"public\".\"child_id_seq\"', 7, true);"));
    }

    #[test]
    fn schema_only_has_no_data_or_values() {
        let sql = planned(RenderOptions {
            schema_only: true,
            ..RenderOptions::default()
        });
        assert!(!sql.contains("COPY "));
        assert!(!sql.contains("setval"));
        assert!(sql.contains("CREATE TABLE"));
    }

    #[test]
    fn data_only_has_only_data_and_values() {
        let sql = planned(RenderOptions {
            data_only: true,
            ..RenderOptions::default()
        });
        assert!(sql.contains("COPY "));
        assert!(sql.contains("setval"));
        assert!(!sql.contains("CREATE TABLE"));
        assert!(!sql.contains("CREATE INDEX"));
        assert!(!sql.contains("CREATE TRIGGER"));
    }

    #[test]
    fn inserts_replace_copy() {
        let sql = planned(RenderOptions {
            inserts: true,
            ..RenderOptions::default()
        });
        assert!(!sql.contains("COPY "));
        assert!(sql.contains("INSERT INTO \"public\".\"child\" VALUES (1);"));
    }

    #[test]
    fn rows_per_insert_groups_rows() {
        let sql = planned(RenderOptions {
            inserts: true,
            rows_per_insert: Some(2),
            ..RenderOptions::default()
        });
        assert!(sql.contains("INSERT INTO \"public\".\"child\" VALUES (1), (2);"));
        assert!(!sql.contains("INSERT INTO \"public\".\"child\" VALUES (1);"));
    }

    #[test]
    fn column_inserts_and_on_conflict() {
        let sql = planned(RenderOptions {
            column_inserts: true,
            on_conflict_do_nothing: true,
            ..RenderOptions::default()
        });
        assert!(sql.contains(
            "INSERT INTO \"public\".\"child\" (\"id\") VALUES (1) ON CONFLICT DO NOTHING;"
        ));
    }

    #[test]
    fn table_filter_keeps_the_selected_table_and_its_ancestors() {
        let sql = planned(RenderOptions {
            tables: vec!["child".to_owned()],
            ..RenderOptions::default()
        });
        assert!(sql.contains("CREATE TABLE \"public\".\"child\""));
        assert!(sql.contains("CREATE TABLE \"public\".\"parent\""));
        assert!(sql.contains("COPY \"public\".\"child\""));
        assert!(sql.contains("child_id_idx"));
        assert!(sql.contains("child_trigger"));
        // Support objects survive.
        assert!(sql.contains("CREATE TYPE \"public\".\"mood\""));
    }

    #[test]
    fn table_filter_excludes_unrelated_tables() {
        let sql = planned(RenderOptions {
            tables: vec!["parent".to_owned()],
            ..RenderOptions::default()
        });
        assert!(sql.contains("CREATE TABLE \"public\".\"parent\""));
        assert!(!sql.contains("CREATE TABLE \"public\".\"child\""));
        assert!(!sql.contains("child_id_idx"));
    }

    #[test]
    fn clean_emits_drops_in_reverse_order() {
        let sql = planned(RenderOptions {
            clean: true,
            if_exists: true,
            ..RenderOptions::default()
        });
        let trigger_drop = sql.find("DROP TRIGGER IF EXISTS").unwrap();
        let table_drop = sql
            .find("DROP TABLE IF EXISTS \"public\".\"child\"")
            .unwrap();
        let type_drop = sql.find("DROP TYPE IF EXISTS").unwrap();
        assert!(trigger_drop < table_drop);
        assert!(table_drop < type_drop);
    }

    #[test]
    fn create_emits_database_and_connect() {
        let sql = planned(RenderOptions {
            create: true,
            ..RenderOptions::default()
        });
        assert!(sql.contains("CREATE DATABASE \"app\" WITH TEMPLATE = template0"));
        assert!(sql.contains("\\connect \"app\""));
        assert!(sql.contains("ENCODING = 'UTF8'"));
        assert!(sql.contains("GRANT CREATE"));
    }

    #[test]
    fn no_acl_suppresses_database_grants() {
        let sql = planned(RenderOptions {
            create: true,
            no_acl: true,
            ..RenderOptions::default()
        });
        assert!(!sql.contains("GRANT CREATE"));
    }

    #[test]
    fn encoding_option_overrides_the_header() {
        let sql = planned(RenderOptions {
            encoding: Some("LATIN1".to_owned()),
            ..RenderOptions::default()
        });
        assert!(sql.contains("SET client_encoding = 'LATIN1';"));
    }

    #[test]
    fn copy_data_is_escaped() {
        let data = vec![TableData {
            schema: "public".to_owned(),
            table: "child".to_owned(),
            columns: vec!["id".to_owned()],
            type_oids: vec![25],
            rows: vec![vec![Some(b"a\tb".to_vec())], vec![None]],
        }];
        let dump = plan(&fixture(), &data, &RenderOptions::default());
        let mut out = Vec::new();
        write_plain(&mut out, &dump, &RenderOptions::default()).unwrap();
        let sql = String::from_utf8(out).unwrap();
        assert!(sql.contains("a\\tb\n\\N\n\\.\n"));
    }
}
