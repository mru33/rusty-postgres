//! Server-side provider for catalog introspection, statistics-maintenance and
//! backup/catalog helper functions.
//!
//! The function registry has no access to the catalog, DDL metadata or commit
//! timestamp store, so the engine installs a [`CatalogExtrasRuntime`] for each
//! statement and applies the mutations it recorded once the statement succeeds.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use rusty_catalog::{
    ACCESS_METHODS, Catalog, ColumnStatistics, FunctionKind, Ident, ObjectAddress, Oid,
    PG_CLASS_RELATION, PG_PROC_RELATION, Privilege, RelKind, RelationStatistics, quote_ident,
};
use rusty_funcs::{
    AttributeStatsArgs, CatalogExtrasRequest, FuncError, RelationStatsArgs, RelationTarget,
};
use rusty_mvcc::{CommitTimestamp, CommitTimestampStore, TransactionId};
use rusty_types::datum::Datum;
use rusty_types::oid;

use crate::ddl::DdlState;
use crate::guc::{GucMap, GucSource};

const PG_CLASS_RELATION_OID: u32 = 1259;
const PG_PROC_RELATION_OID: u32 = 1255;
const PG_NAMESPACE_RELATION_OID: u32 = 2615;
const PG_TYPE_RELATION_OID: u32 = 1247;
const PG_DATABASE_RELATION_OID: u32 = 1262;
const PG_AUTHID_RELATION_OID: u32 = 1260;
const PG_TRIGGER_RELATION_OID: u32 = 2620;
const PG_CONSTRAINT_RELATION_OID: u32 = 2606;
const PG_ATTRDEF_RELATION_OID: u32 = 2604;
const PG_EXTENSION_RELATION_OID: u32 = 3079;
const PG_EVENT_TRIGGER_RELATION_OID: u32 = 3466;
/// Seconds between the Unix epoch and the PostgreSQL epoch (2000-01-01).
const POSTGRES_EPOCH_UNIX_SECONDS: i64 = 946_684_800;

/// One durable change recorded by a catalog-extras call.
#[derive(Clone, Debug)]
pub(crate) enum CatalogMutation {
    /// Reset `pg_class` statistics for a relation.
    ClearRelationStats { oid: u32 },
    /// Update `pg_class` (and, when present, relation statistics) fields.
    RestoreRelationStats {
        oid: u32,
        relpages: Option<i32>,
        reltuples: Option<f32>,
        relallvisible: Option<i32>,
        relallfrozen: Option<i32>,
    },
    /// Remove one column's statistics.
    ClearAttributeStats { oid: u32, attnum: i16 },
    /// Insert or replace one column's statistics.
    RestoreAttributeStats {
        oid: u32,
        attnum: i16,
        column: ColumnStatistics,
        row_count: u64,
    },
    /// Advance the catalog OID allocator past `oid`.
    ReserveOid { oid: u32 },
}

/// Live server state available to catalog-extras functions during one
/// statement.
pub(crate) struct CatalogExtrasRuntime {
    catalog: Catalog,
    ddl: DdlState,
    commit_ts: Arc<CommitTimestampStore>,
    mutations: Vec<CatalogMutation>,
}

/// Structured object identity used by the object-addressing functions.
#[derive(Clone, Debug)]
struct ObjectIdentity {
    object_type: String,
    schema: Option<String>,
    name: Option<String>,
    identity: String,
    names: Vec<String>,
    args: Vec<String>,
}

impl CatalogExtrasRuntime {
    /// Creates a runtime over the current catalog and DDL snapshot.
    pub(crate) fn new(
        catalog: Catalog,
        ddl: DdlState,
        commit_ts: Arc<CommitTimestampStore>,
    ) -> Self {
        Self {
            catalog,
            ddl,
            commit_ts,
            mutations: Vec::new(),
        }
    }

    /// Takes the mutations recorded so far.
    pub(crate) fn take_mutations(&mut self) -> Vec<CatalogMutation> {
        std::mem::take(&mut self.mutations)
    }

    /// Evaluates one catalog-extras request.
    pub(crate) fn evaluate(&mut self, request: &CatalogExtrasRequest) -> Result<Datum, FuncError> {
        match request {
            CatalogExtrasRequest::AvailableExtensionVersions => {
                self.available_extension_versions()
            }
            CatalogExtrasRequest::ExtensionUpdatePaths { name } => {
                self.extension_update_paths(name)
            }
            CatalogExtrasRequest::ExtensionConfigDump {
                table_oid,
                condition,
            } => self.extension_config_dump(*table_oid, condition),
            CatalogExtrasRequest::ClearRelationStats { target } => {
                self.clear_relation_stats(target)
            }
            CatalogExtrasRequest::ClearAttributeStats {
                target,
                attname,
                attnum,
                inherited,
            } => self.clear_attribute_stats(target, attname.as_deref(), *attnum, *inherited),
            CatalogExtrasRequest::RestoreRelationStats { target, args } => {
                self.restore_relation_stats(target, args)
            }
            CatalogExtrasRequest::RestoreAttributeStats {
                target,
                attname,
                attnum,
                inherited,
                args,
            } => self.restore_attribute_stats(
                target,
                attname.as_deref(),
                *attnum,
                *inherited,
                args,
            ),
            CatalogExtrasRequest::IdentifyObject {
                classid,
                objid,
                objsubid,
            } => self.identify_object(*classid, *objid, *objsubid),
            CatalogExtrasRequest::IdentifyObjectAsAddress {
                classid,
                objid,
                objsubid,
            } => self.identify_object_as_address(*classid, *objid, *objsubid),
            CatalogExtrasRequest::GetObjectAddress {
                object_type,
                object_names,
                object_args,
            } => self.get_object_address(object_type, object_names, object_args),
            CatalogExtrasRequest::ShowAllFileSettings => self.show_all_file_settings(),
            CatalogExtrasRequest::XactCommitTimestamp { xid } => self.commit_timestamp(*xid),
            CatalogExtrasRequest::XactCommitTimestampOrigin { xid } => {
                self.commit_timestamp_origin(*xid)
            }
            CatalogExtrasRequest::AvailableExtensions => self.available_extensions(),
            CatalogExtrasRequest::HbaFileRules => self.hba_file_rules(),
            CatalogExtrasRequest::IdentFileMappings => self.ident_file_mappings(),
            CatalogExtrasRequest::TablespaceDatabases { tablespace } => {
                self.tablespace_databases(*tablespace)
            }
            CatalogExtrasRequest::NextOid {
                relation_oid,
                attname,
                index_oid,
            } => self.next_oid(*relation_oid, attname, *index_oid),
            CatalogExtrasRequest::HashPartitionKeyCount { parent_oid } => {
                self.hash_partition_key_count(*parent_oid)
            }
            CatalogExtrasRequest::ValidateSqlFunction { function_oid } => {
                self.validate_sql_function(*function_oid)
            }
            CatalogExtrasRequest::ValidateInternalFunction { function_oid } => {
                self.validate_internal_function(*function_oid)
            }
            CatalogExtrasRequest::ValidateCFunction { function_oid } => {
                self.validate_c_function(*function_oid)
            }
            CatalogExtrasRequest::AmValidate { oid } => self.am_validate(*oid),
            CatalogExtrasRequest::RowSecurityActive { relation_oid } => {
                self.row_security_active(*relation_oid)
            }
            CatalogExtrasRequest::BrinSummarizeNewValues { .. }
            | CatalogExtrasRequest::BrinSummarizeRange { .. }
            | CatalogExtrasRequest::BrinDesummarizeRange { .. }
            | CatalogExtrasRequest::GinCleanPendingList { .. } => {
                // Requires engine index storage; handled by the engine provider.
                Ok(Datum::Null)
            }
            CatalogExtrasRequest::GetFunctionSqlBody { function_oid } => {
                self.get_function_sqlbody(*function_oid)
            }
            CatalogExtrasRequest::GetPartitionConstraintDef { relation_oid } => {
                self.get_partition_constraintdef(*relation_oid)
            }
        }
    }

    fn row_security_active(&self, relation_oid: u32) -> Result<Datum, FuncError> {
        let Some(ctx) = rusty_funcs::session_context() else {
            return Ok(Datum::Bool(false));
        };
        if matches!(
            ctx.setting("row_security")
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("off" | "false" | "0")
        ) {
            return Ok(Datum::Bool(false));
        }
        let Ok(rel) = self.catalog.relation_by_oid(rusty_catalog::Oid::new(relation_oid)) else {
            return Ok(Datum::Bool(false));
        };
        if !rel.row_security || rel.is_system() {
            return Ok(Datum::Bool(false));
        }
        let user = ctx.user.as_str();
        let role = self.catalog.role(user).ok();
        let is_super = role.is_some_and(|r| r.superuser)
            || (role.is_none() && user.eq_ignore_ascii_case("postgres"));
        let bypass_rls = role.is_some_and(|r| r.bypass_rls);
        let current_oid = role.map(|r| r.oid).unwrap_or(Oid::INVALID);
        let is_owner = rel.owner == current_oid;
        if (is_super || bypass_rls || is_owner) && !rel.force_row_security {
            return Ok(Datum::Bool(false));
        }
        Ok(Datum::Bool(true))
    }

    fn get_function_sqlbody(&self, function_oid: u32) -> Result<Datum, FuncError> {
        let Ok(_function) = self.catalog.function_by_oid(rusty_catalog::Oid::new(function_oid)) else {
            return Ok(Datum::Null);
        };
        if let Some(meta) = self.ddl.functions.get(&function_oid) {
            // SQL-language routines can expose a SQL body.
            if meta.language.eq_ignore_ascii_case("sql") {
                if let Some(body) = meta.body.as_deref() {
                    let src = body.trim();
                    if !src.is_empty() {
                        return Ok(Datum::Text(src.to_owned()));
                    }
                }
            }
        }
        Ok(Datum::Null)
    }

    fn get_partition_constraintdef(&self, relation_oid: u32) -> Result<Datum, FuncError> {
        let Ok(rel) = self.catalog.relation_by_oid(rusty_catalog::Oid::new(relation_oid)) else {
            return Ok(Datum::Null);
        };
        let Some(bound) = rel.partition_bound.as_ref() else {
            return Ok(Datum::Null);
        };
        let Some(parent_oid) = rel.parents.first().copied() else {
            return Ok(Datum::Null);
        };
        let Ok(parent) = self.catalog.relation_by_oid(parent_oid) else {
            return Ok(Datum::Null);
        };
        let Some(key) = parent.partition_key.as_ref() else {
            return Ok(Datum::Null);
        };
        let expr = Self::partition_constraint_expr(parent, key, bound);
        Ok(expr.map(Datum::Text).unwrap_or(Datum::Null))
    }

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn partition_constraint_expr(
    parent: &rusty_catalog::relation::Relation,
    key: &rusty_catalog::relation::PartitionKey,
    bound: &rusty_catalog::relation::PartitionBound,
) -> Option<String> {
    use rusty_catalog::relation::PartitionBound as B;
    use rusty_catalog::relation::PartitionBoundValue as V;
    let cols: Vec<String> = key
        .columns
        .iter()
        .map(|col| {
            let attnum = col.attnum;
            if attnum == 0 {
                if let Some(expr) = &col.expression {
                    return expr.clone();
                }
            }
            parent
                .attribute_by_number(attnum)
                .map(|a| Self::quote_ident(&a.name))
                .unwrap_or_else(|_| format!("\"col_{attnum}\""))
        })
        .collect();
    if cols.is_empty() {
        return None;
    }
    let col = &cols[0];
    match bound {
        B::Range { from, to } => {
            let mut parts = Vec::new();
            if let Some(value) = from.first() {
                match value {
                    V::MinValue => {}
                    V::MaxValue => parts.push("false".to_owned()),
                    V::Null => parts.push(format!("{col} IS NULL")),
                    _ => parts.push(format!("({col} IS NOT NULL AND {col} >= {})", value.render_display())),
                }
            }
            if let Some(value) = to.first() {
                match value {
                    V::MaxValue => {}
                    V::MinValue => parts.push("false".to_owned()),
                    V::Null => parts.push(format!("{col} IS NULL")),
                    _ => parts.push(format!("({col} IS NOT NULL AND {col} < {})", value.render_display())),
                }
            }
            if parts.is_empty() {
                Some("true".to_owned())
            } else {
                Some(parts.join(" AND "))
            }
        }
        B::List { values } => {
            let mut items = Vec::new();
            let mut has_null = false;
            for row in values {
                let Some(value) = row.first() else { continue; };
                match value {
                    V::Null => has_null = true,
                    _ => items.push(format!("{col} = {}", value.render_display())),
                }
            }
            let mut expr_parts = Vec::new();
            if !items.is_empty() {
                expr_parts.push(if items.len() == 1 {
                    items[0].clone()
                } else {
                    format!("({})", items.join(" OR "))
                });
            }
            if has_null {
                expr_parts.push(format!("{col} IS NULL"));
            }
            if expr_parts.is_empty() {
                Some("false".to_owned())
            } else {
                Some(expr_parts.join(" OR "))
            }
        }
        B::Hash { modulus, remainder } => Some(format!(
            "satisfies_hash_partition({}::oid, {modulus}, {remainder}, {col})",
            parent.oid.value()
        )),
        B::Default => None,
    }
}

    // -- Extensions ----------------------------------------------------------

    fn available_extension_versions(&self) -> Result<Datum, FuncError> {
        let rows = crate::extension::BUILTIN_EXTENSIONS
            .iter()
            .map(|extension| {
                let installed = self.ddl.extensions.values().any(|meta| {
                    meta.name == extension.name && meta.version == extension.default_version
                });
                composite_row(&[
                    Datum::Text(extension.name.to_owned()),
                    Datum::Text(extension.default_version.to_owned()),
                    Datum::Bool(installed),
                    Datum::Bool(true),
                    Datum::Bool(false),
                    Datum::Bool(false),
                    Datum::Null,
                    Datum::Null,
                    Datum::Text(extension.comment.to_owned()),
                ])
            })
            .collect();
        Ok(Datum::Array(rows))
    }

    fn extension_update_paths(&self, name: &str) -> Result<Datum, FuncError> {
        validate_extension_name(name)?;
        if crate::extension::builtin_extension(name).is_none() {
            return Err(runtime_error(
                "0A000",
                format!("extension \"{name}\" is not available"),
            ));
        }
        // Every built-in extension ships a single installable version and no
        // update scripts, so there are no distinct source/target pairs. PG's
        // pg_extension_update_paths() returns an empty set in that case.
        Ok(Datum::Array(Vec::new()))
    }

    fn extension_config_dump(
        &mut self,
        _table_oid: u32,
        _condition: &str,
    ) -> Result<Datum, FuncError> {
        // Extension SQL scripts are not executed by this server, so there is
        // no CREATE EXTENSION script context in which this function is valid.
        Err(runtime_error(
            "0A000",
            "pg_extension_config_dump() can only be called from an SQL script executed by CREATE EXTENSION",
        ))
    }

    // -- Statistics maintenance ---------------------------------------------

    /// Resolves a relation target and validates that its statistics may be
    /// modified.
    fn resolve_stats_relation(&self, target: &RelationTarget) -> Result<u32, FuncError> {
        let (oid, display) = match target {
            RelationTarget::Oid(oid) => {
                let oid_value = Oid::new(*oid);
                let relation = self.catalog.relation_by_oid(oid_value).map_err(|_| {
                    runtime_error(
                        "42P01",
                        format!("relation with OID {oid} does not exist"),
                    )
                })?;
                (relation.oid, format_qualified(&self.catalog, relation))
            }
            RelationTarget::Name { schema, name } => {
                if let Some(schema_name) = schema {
                    let namespace = self.catalog.namespace(schema_name).map_err(|_| {
                        runtime_error(
                            "3F000",
                            format!("schema \"{schema_name}\" does not exist"),
                        )
                    })?;
                    match self.catalog.relation_in(namespace.oid, name) {
                        Ok(relation) => (relation.oid, format!("{schema_name}.{name}")),
                        Err(_) => {
                            return Err(runtime_error(
                                "42P01",
                                format!("relation \"{schema_name}.{name}\" does not exist"),
                            ));
                        }
                    }
                } else {
                    match self.catalog.relation(name) {
                        Ok(relation) => (relation.oid, name.clone()),
                        Err(_) => {
                            return Err(runtime_error(
                                "42P01",
                                format!("relation \"{name}\" does not exist"),
                            ));
                        }
                    }
                }
            }
        };
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(|error| runtime_error("42704", error.to_string()))?;
        if !matches!(
            relation.relkind,
            RelKind::Table
                | RelKind::MaterializedView
                | RelKind::ForeignTable
                | RelKind::PartitionedTable
        ) {
            return Err(runtime_error(
                "42809",
                format!("cannot modify statistics for relation \"{display}\""),
            ));
        }
        check_stats_privilege(&self.catalog, relation.oid.value(), &relation.name)?;
        Ok(oid.value())
    }

    /// Resolves a column of a relation by name or number for statistics
    /// functions.
    fn resolve_stats_column(
        &self,
        oid: u32,
        attname: Option<&str>,
        attnum: Option<i16>,
        operation: &str,
    ) -> Result<i16, FuncError> {
        let relation = self
            .catalog
            .relation_by_oid(Oid::new(oid))
            .map_err(|error| runtime_error("42704", error.to_string()))?;
        match (attname, attnum) {
            (Some(name), None) => {
                let attribute = relation
                    .attribute(name)
                    .map_err(|_| {
                        runtime_error(
                            "42703",
                            format!(
                                "column \"{name}\" of relation \"{}\" does not exist",
                                relation.name
                            ),
                        )
                    })?;
                if attribute.dropped {
                    return Err(runtime_error(
                        "42703",
                        format!(
                            "column \"{name}\" of relation \"{}\" does not exist",
                            relation.name
                        ),
                    ));
                }
                if attribute.attnum < 0 {
                    return Err(runtime_error(
                        "0A000",
                        format!(
                            "cannot {operation} statistics on system column \"{name}\""
                        ),
                    ));
                }
                Ok(attribute.attnum)
            }
            (None, Some(number)) => {
                if number < 0 {
                    return Err(runtime_error(
                        "0A000",
                        format!("cannot {operation} statistics on system column \"{number}\""),
                    ));
                }
                let attribute = relation.attribute_by_number(number).map_err(|_| {
                    runtime_error(
                        "42703",
                        format!(
                            "column {number} of relation \"{}\" does not exist",
                            relation.name
                        ),
                    )
                })?;
                if attribute.dropped {
                    return Err(runtime_error(
                        "42703",
                        format!(
                            "column {number} of relation \"{}\" does not exist",
                            relation.name
                        ),
                    ));
                }
                Ok(number)
            }
            _ => Err(runtime_error(
                "22023",
                "must specify either \"attname\" or \"attnum\"",
            )),
        }
    }

    fn clear_relation_stats(&mut self, target: &RelationTarget) -> Result<Datum, FuncError> {
        let oid = self.resolve_stats_relation(target)?;
        let mut relation = self
            .catalog
            .relation_by_oid(Oid::new(oid))
            .map_err(|error| runtime_error("42704", error.to_string()))?
            .clone();
        relation.relpages = 0;
        relation.reltuples = -1.0;
        relation.relallvisible = 0;
        relation.relallfrozen = 0;
        self.catalog
            .replace_relation(relation)
            .map_err(|error| runtime_error("XX000", error.to_string()))?;
        self.mutations
            .push(CatalogMutation::ClearRelationStats { oid });
        Ok(Datum::Null)
    }

    fn restore_relation_stats(
        &mut self,
        target: &RelationTarget,
        args: &RelationStatsArgs,
    ) -> Result<Datum, FuncError> {
        let oid = self.resolve_stats_relation(target)?;
        let mut relation = self
            .catalog
            .relation_by_oid(Oid::new(oid))
            .map_err(|error| runtime_error("42704", error.to_string()))?
            .clone();
        if let Some(pages) = args.relpages {
            relation.relpages = pages;
        }
        if let Some(tuples) = args.reltuples {
            relation.reltuples = tuples;
        }
        if let Some(visible) = args.relallvisible {
            relation.relallvisible = visible;
        }
        if let Some(frozen) = args.relallfrozen {
            relation.relallfrozen = frozen;
        }
        self.catalog
            .replace_relation(relation.clone())
            .map_err(|error| runtime_error("XX000", error.to_string()))?;
        if let Some(tuples) = args.reltuples
            && let Some(statistics) = self.ddl.relation_statistics.get_mut(&oid)
        {
            statistics.row_count = tuples.max(0.0).round() as u64;
            self.catalog
                .set_relation_statistics(Oid::new(oid), statistics.clone());
        } else if let Some(statistics) = self.ddl.relation_statistics.get(&oid) {
            self.catalog
                .set_relation_statistics(Oid::new(oid), statistics.clone());
        }
        self.mutations.push(CatalogMutation::RestoreRelationStats {
            oid,
            relpages: args.relpages,
            reltuples: args.reltuples,
            relallvisible: args.relallvisible,
            relallfrozen: args.relallfrozen,
        });
        Ok(Datum::Bool(args.all_valid))
    }

    fn clear_attribute_stats(
        &mut self,
        target: &RelationTarget,
        attname: Option<&str>,
        attnum: Option<i16>,
        inherited: bool,
    ) -> Result<Datum, FuncError> {
        let oid = self.resolve_stats_relation(target)?;
        let attnum = self.resolve_stats_column(oid, attname, attnum, "clear")?;
        if inherited {
            return Ok(Datum::Null);
        }
        if let Some(statistics) = self.ddl.relation_statistics.get_mut(&oid) {
            statistics.columns.remove(&attnum);
            self.catalog
                .set_relation_statistics(Oid::new(oid), statistics.clone());
            self.mutations
                .push(CatalogMutation::ClearAttributeStats { oid, attnum });
        }
        Ok(Datum::Null)
    }

    fn restore_attribute_stats(
        &mut self,
        target: &RelationTarget,
        attname: Option<&str>,
        attnum: Option<i16>,
        _inherited: bool,
        args: &AttributeStatsArgs,
    ) -> Result<Datum, FuncError> {
        let oid = self.resolve_stats_relation(target)?;
        let attnum = self.resolve_stats_column(oid, attname, attnum, "modify")?;
        let relation = self
            .catalog
            .relation_by_oid(Oid::new(oid))
            .map_err(|error| runtime_error("42704", error.to_string()))?;
        let row_count = if relation.reltuples >= 0.0 {
            relation.reltuples.round().max(0.0) as u64
        } else {
            0
        };
        let mut statistics = self
            .ddl
            .relation_statistics
            .get(&oid)
            .cloned()
            .unwrap_or_else(|| RelationStatistics {
                row_count,
                columns: BTreeMap::new(),
            });
        let mut column = statistics
            .columns
            .get(&attnum)
            .cloned()
            .unwrap_or_default();
        if let Some(null_frac) = args.null_frac {
            column.null_fraction = null_frac;
        }
        if let Some(width) = args.avg_width {
            column.avg_width = Some(width);
        }
        if let Some(distinct) = args.n_distinct {
            column.distinct_count = if distinct < 0.0 {
                if row_count > 0 {
                    -distinct * row_count as f64
                } else {
                    0.0
                }
            } else {
                distinct
            };
        }
        if let (Some(values), Some(frequencies)) =
            (&args.most_common_vals, &args.most_common_freqs)
        {
            column.common_values = values
                .iter()
                .zip(frequencies.iter())
                .map(|(value, frequency)| (value.clone(), *frequency))
                .collect();
        }
        if let Some(bounds) = &args.histogram_bounds
            && !bounds.is_empty()
        {
            column.min = bounds.first().cloned();
            column.max = bounds.last().cloned();
        }
        if let Some(correlation) = args.correlation {
            column.correlation = Some(correlation);
        }
        statistics.columns.insert(attnum, column.clone());
        self.ddl.relation_statistics.insert(oid, statistics.clone());
        self.catalog
            .set_relation_statistics(Oid::new(oid), statistics);
        self.mutations.push(CatalogMutation::RestoreAttributeStats {
            oid,
            attnum,
            column,
            row_count,
        });
        Ok(Datum::Bool(args.all_valid))
    }

    // -- Object addressing ---------------------------------------------------

    fn identify_object(
        &self,
        classid: u32,
        objid: u32,
        objsubid: i32,
    ) -> Result<Datum, FuncError> {
        let fallback = fallback_object_type(classid)?;
        let identity = self.resolve_object(classid, objid, objsubid)?;
        let row = match identity {
            Some(identity) => composite_row(&[
                Datum::Text(identity.object_type),
                identity.schema.map_or(Datum::Null, Datum::Text),
                identity.name.map_or(Datum::Null, Datum::Text),
                Datum::Text(identity.identity),
            ]),
            None => composite_row(&[
                Datum::Text(fallback.to_owned()),
                Datum::Null,
                Datum::Null,
                Datum::Null,
            ]),
        };
        Ok(Datum::Array(vec![row]))
    }

    fn identify_object_as_address(
        &self,
        classid: u32,
        objid: u32,
        objsubid: i32,
    ) -> Result<Datum, FuncError> {
        let fallback = fallback_object_type(classid)?;
        let identity = self.resolve_object(classid, objid, objsubid)?;
        let row = match identity {
            Some(identity) => composite_row(&[
                Datum::Text(identity.object_type),
                Datum::Array(identity.names.into_iter().map(Datum::Text).collect()),
                Datum::Array(identity.args.into_iter().map(Datum::Text).collect()),
            ]),
            None => composite_row(&[
                Datum::Text(fallback.to_owned()),
                Datum::Null,
                Datum::Null,
            ]),
        };
        Ok(Datum::Array(vec![row]))
    }

    fn get_object_address(
        &self,
        object_type: &str,
        object_names: &[String],
        object_args: &[String],
    ) -> Result<Datum, FuncError> {
        let address = self.lookup_object_address(object_type, object_names, object_args)?;
        let row = composite_row(&[
            Datum::Oid(address.0),
            Datum::Oid(address.1),
            Datum::Int4(address.2),
        ]);
        Ok(Datum::Array(vec![row]))
    }

    fn lookup_object_address(
        &self,
        object_type: &str,
        object_names: &[String],
        object_args: &[String],
    ) -> Result<(u32, u32, i32), FuncError> {
        let object_type = object_type.to_ascii_lowercase();
        match object_type.as_str() {
            "table" | "index" | "sequence" | "view" | "materialized view"
            | "foreign table" => {
                let (schema, name) = split_relation_name(object_names)?;
                if object_type == "index" {
                    let index = self.find_index(schema.as_deref(), &name)?;
                    Ok((PG_CLASS_RELATION.value(), index.oid.value(), 0))
                } else {
                    let relation = self.find_relation(schema.as_deref(), &name)?;
                    Ok((PG_CLASS_RELATION.value(), relation.oid.value(), 0))
                }
            }
            "table column" | "column" | "attribute" => {
                if object_names.len() < 2 || object_names.len() > 3 {
                    return Err(runtime_error(
                        "22023",
                        "name list length must be either 2 or 3",
                    ));
                }
                let (schema, relation_name, column_name) = if object_names.len() == 3 {
                    (
                        Some(object_names[0].as_str()),
                        object_names[1].clone(),
                        object_names[2].clone(),
                    )
                } else {
                    (None, object_names[0].clone(), object_names[1].clone())
                };
                let relation = self.find_relation(schema, &relation_name)?;
                let attribute = relation.attribute(&column_name).map_err(|_| {
                    runtime_error(
                        "42703",
                        format!(
                            "column \"{column_name}\" of relation \"{}\" does not exist",
                            relation.name
                        ),
                    )
                })?;
                Ok((
                    PG_CLASS_RELATION.value(),
                    relation.oid.value(),
                    i32::from(attribute.attnum),
                ))
            }
            "schema" => {
                let name = single_name(object_names)?;
                let namespace = self.catalog.namespace(&name).map_err(|_| {
                    runtime_error("3F000", format!("schema \"{name}\" does not exist"))
                })?;
                Ok((PG_NAMESPACE_RELATION_OID, namespace.oid.value(), 0))
            }
            "function" | "procedure" | "aggregate" | "routine" => {
                let (schema, name) = split_relation_name(object_names)?;
                let mut arg_types = Vec::with_capacity(object_args.len());
                for argument in object_args {
                    let type_oid = resolve_type_oid(&self.catalog, argument).ok_or_else(|| {
                        runtime_error("42704", format!("type \"{argument}\" does not exist"))
                    })?;
                    arg_types.push(Oid::new(type_oid));
                }
                let function_oid = self.find_function(schema.as_deref(), &name, &arg_types)?;
                Ok((PG_PROC_RELATION.value(), function_oid, 0))
            }
            "type" | "domain" => {
                let (schema, name) = split_relation_name(object_names)?;
                let type_oid = self.find_type_oid(schema.as_deref(), &name)?;
                Ok((PG_TYPE_RELATION_OID, type_oid, 0))
            }
            "database" => {
                let name = single_name(object_names)?;
                let database = self.catalog.database(&name).map_err(|_| {
                    runtime_error("3D000", format!("database \"{name}\" does not exist"))
                })?;
                Ok((PG_DATABASE_RELATION_OID, database.oid.value(), 0))
            }
            "role" => {
                let name = single_name(object_names)?;
                let role = self.catalog.role(&name).map_err(|_| {
                    runtime_error("42704", format!("role \"{name}\" does not exist"))
                })?;
                Ok((PG_AUTHID_RELATION_OID, role.oid.value(), 0))
            }
            "trigger" => {
                if object_names.len() != 3 {
                    return Err(runtime_error(
                        "22023",
                        "name list length must be exactly 3",
                    ));
                }
                let schema = object_names[0].clone();
                let table = object_names[1].clone();
                let trigger_name = object_names[2].clone();
                let relation = self.find_relation(Some(&schema), &table)?;
                let trigger = self
                    .ddl
                    .triggers
                    .values()
                    .find(|trigger| {
                        trigger.relation == relation.oid.value()
                            && trigger.name == normalize_identifier(&trigger_name)
                    })
                    .ok_or_else(|| {
                        runtime_error(
                            "42704",
                            format!(
                                "trigger \"{trigger_name}\" for table \"{table}\" does not exist"
                            ),
                        )
                    })?;
                Ok((PG_TRIGGER_RELATION_OID, trigger.oid, 0))
            }
            "table constraint" | "constraint" => {
                if object_names.len() != 3 {
                    return Err(runtime_error(
                        "22023",
                        "name list length must be exactly 3",
                    ));
                }
                let schema = object_names[0].clone();
                let table = object_names[1].clone();
                let constraint_name = object_names[2].clone();
                let relation = self.find_relation(Some(&schema), &table)?;
                let normalized = normalize_identifier(&constraint_name);
                if let Some(constraint) = self
                    .catalog
                    .constraints_on(relation.oid)
                    .find(|constraint| constraint.name == normalized)
                {
                    return Ok((PG_CONSTRAINT_RELATION_OID, constraint.oid.value(), 0));
                }
                if let Some(check) = self
                    .ddl
                    .table_checks
                    .values()
                    .find(|check| {
                        check.relation == relation.oid.value() && check.name == normalized
                    })
                {
                    return Ok((PG_CONSTRAINT_RELATION_OID, check.oid, 0));
                }
                if let Some(foreign_key) = self
                    .ddl
                    .foreign_keys
                    .values()
                    .find(|foreign_key| {
                        foreign_key.relation == relation.oid.value()
                            && foreign_key.name == normalized
                    })
                {
                    return Ok((PG_CONSTRAINT_RELATION_OID, foreign_key.oid, 0));
                }
                Err(runtime_error(
                    "42704",
                    format!("constraint \"{constraint_name}\" for table \"{table}\" does not exist"),
                ))
            }
            "extension" => {
                let name = single_name(object_names)?;
                let extension = self
                    .ddl
                    .extensions
                    .values()
                    .find(|meta| meta.name == normalize_identifier(&name))
                    .ok_or_else(|| {
                        runtime_error("42704", format!("extension \"{name}\" does not exist"))
                    })?;
                Ok((PG_EXTENSION_RELATION_OID, extension.oid, 0))
            }
            "event trigger" => {
                let name = single_name(object_names)?;
                let trigger = self
                    .ddl
                    .event_triggers
                    .values()
                    .find(|meta| meta.name == normalize_identifier(&name))
                    .ok_or_else(|| {
                        runtime_error(
                            "42704",
                            format!("event trigger \"{name}\" does not exist"),
                        )
                    })?;
                Ok((PG_EVENT_TRIGGER_RELATION_OID, trigger.oid, 0))
            }
            "default value" => Err(runtime_error(
                "42704",
                "default values are not addressable in this catalog",
            )),
            other => Err(runtime_error(
                "22023",
                format!("unsupported object type \"{other}\""),
            )),
        }
    }

    fn find_relation(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<rusty_catalog::Relation, FuncError> {
        let relation = match schema {
            Some(schema) => {
                let namespace = self.catalog.namespace(schema).map_err(|_| {
                    runtime_error("3F000", format!("schema \"{schema}\" does not exist"))
                })?;
                self.catalog
                    .relation_in(namespace.oid, name)
                    .map_err(|_| {
                        runtime_error(
                            "42P01",
                            format!("relation \"{schema}.{name}\" does not exist"),
                        )
                    })?
            }
            None => self.catalog.relation(name).map_err(|_| {
                runtime_error("42P01", format!("relation \"{name}\" does not exist"))
            })?,
        };
        Ok(relation.clone())
    }

    fn find_index(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<rusty_catalog::IndexEntry, FuncError> {
        let normalized = normalize_identifier(name);
        let namespace_oid = match schema {
            Some(schema) => Some(
                self.catalog
                    .namespace(schema)
                    .map_err(|_| {
                        runtime_error("3F000", format!("schema \"{schema}\" does not exist"))
                    })?
                    .oid,
            ),
            None => None,
        };
        self.catalog
            .indexes()
            .find(|index| {
                index.name == normalized
                    && namespace_oid.is_none_or(|namespace| index.namespace == namespace)
            })
            .cloned()
            .ok_or_else(|| {
                runtime_error(
                    "42P01",
                    match schema {
                        Some(schema) => format!("index \"{schema}.{name}\" does not exist"),
                        None => format!("index \"{name}\" does not exist"),
                    },
                )
            })
    }

    fn find_type_oid(&self, schema: Option<&str>, name: &str) -> Result<u32, FuncError> {
        if let Some(type_oid) = resolve_type_oid(&self.catalog, name) {
            match schema {
                None => return Ok(type_oid),
                Some(schema_name) => {
                    let namespace = self.catalog.namespace(schema_name).map_err(|_| {
                        runtime_error(
                            "3F000",
                            format!("schema \"{schema_name}\" does not exist"),
                        )
                    })?;
                    if self
                        .catalog
                        .type_by_oid(Oid::new(type_oid))
                        .is_ok_and(|entry| entry.namespace == namespace.oid)
                    {
                        return Ok(type_oid);
                    }
                }
            }
        }
        let entry = match schema {
            Some(schema) => {
                let namespace = self.catalog.namespace(schema).map_err(|_| {
                    runtime_error("3F000", format!("schema \"{schema}\" does not exist"))
                })?;
                self.catalog.type_in(namespace.oid, name).map_err(|_| {
                    runtime_error("42704", format!("type \"{schema}.{name}\" does not exist"))
                })?
            }
            None => self.catalog.type_entry(name).map_err(|_| {
                runtime_error("42704", format!("type \"{name}\" does not exist"))
            })?,
        };
        Ok(entry.oid.value())
    }

    fn find_function(
        &self,
        schema: Option<&str>,
        name: &str,
        arg_types: &[Oid],
    ) -> Result<u32, FuncError> {
        let normalized = normalize_identifier(name);
        if let Some(schema) = schema {
            let namespace = self.catalog.namespace(schema).map_err(|_| {
                runtime_error("3F000", format!("schema \"{schema}\" does not exist"))
            })?;
            if let Some(entry) = self.catalog.functions().find(|entry| {
                entry.name == normalized
                    && entry.namespace == namespace.oid
                    && entry.arg_types == arg_types
            }) {
                return Ok(entry.oid.value());
            }
        } else if let Ok(entry) = self.catalog.find_function(name, arg_types) {
            return Ok(entry.oid.value());
        }
        let raw_args: Vec<u32> = arg_types.iter().map(|oid| oid.value()).collect();
        let expected_namespace = schema
            .map(normalize_identifier)
            .unwrap_or_else(|| "pg_catalog".to_owned());
        if expected_namespace == "pg_catalog"
            && let Ok(definition) = builtin_registry().lookup(name, &raw_args)
        {
            return Ok(definition.oid);
        }
        let display_args = arg_types
            .iter()
            .map(|type_oid| format_type_name(&self.catalog, type_oid.value()))
            .collect::<Vec<_>>()
            .join(", ");
        Err(runtime_error(
            "42883",
            format!("function {name}({display_args}) does not exist"),
        ))
    }

    fn resolve_object(
        &self,
        classid: u32,
        objid: u32,
        objsubid: i32,
    ) -> Result<Option<ObjectIdentity>, FuncError> {
        match classid {
            class if class == PG_CLASS_RELATION_OID => {
                if let Ok(relation) = self.catalog.relation_by_oid(Oid::new(objid)) {
                    return self.relation_identity(relation, objsubid);
                }
                if objsubid == 0
                    && let Ok(index) = self.catalog.index_by_oid(Oid::new(objid))
                {
                    let schema = self
                        .catalog
                        .namespace_by_oid(index.namespace)
                        .map(|namespace| namespace.name.clone())
                        .unwrap_or_else(|_| "pg_catalog".to_owned());
                    let quoted_schema = quote_ident(&schema);
                    let quoted_name = quote_ident(&index.name);
                    return Ok(Some(ObjectIdentity {
                        object_type: "index".to_owned(),
                        schema: Some(quoted_schema.clone()),
                        name: Some(quoted_name.clone()),
                        identity: format!("{quoted_schema}.{quoted_name}"),
                        names: vec![schema, index.name.clone()],
                        args: Vec::new(),
                    }));
                }
                Ok(None)
            }
            class if class == PG_NAMESPACE_RELATION_OID => {
                let Ok(namespace) = self.catalog.namespace_by_oid(Oid::new(objid)) else {
                    return Ok(None);
                };
                let quoted = quote_ident(&namespace.name);
                Ok(Some(ObjectIdentity {
                    object_type: "schema".to_owned(),
                    schema: None,
                    name: Some(quoted.clone()),
                    identity: quoted,
                    names: vec![namespace.name.clone()],
                    args: Vec::new(),
                }))
            }
            class if class == PG_PROC_RELATION_OID => {
                if let Ok(function) = self.catalog.function_by_oid(Oid::new(objid)) {
                    let schema = self
                        .catalog
                        .namespace_by_oid(function.namespace)
                        .map(|namespace| namespace.name.clone())
                        .unwrap_or_else(|_| "pg_catalog".to_owned());
                    let object_type = match function.kind {
                        FunctionKind::Aggregate => "aggregate",
                        FunctionKind::Procedure => "procedure",
                        FunctionKind::Normal | FunctionKind::Window => "function",
                    };
                    let arg_names: Vec<String> = function
                        .arg_types
                        .iter()
                        .map(|type_oid| format_type_name(&self.catalog, type_oid.value()))
                        .collect();
                    let quoted_schema = quote_ident(&schema);
                    let quoted_name = quote_ident(&function.name);
                    let identity = format!(
                        "{quoted_schema}.{quoted_name}({})",
                        arg_names.join(", ")
                    );
                    return Ok(Some(ObjectIdentity {
                        object_type: object_type.to_owned(),
                        schema: Some(quoted_schema),
                        name: None,
                        identity,
                        names: vec![schema, function.name.clone()],
                        args: arg_names,
                    }));
                }
                let builtins = builtin_registry();
                if let Some(definition) = builtins.get_by_oid(objid) {
                    let object_type = match definition.kind {
                        rusty_funcs::FunctionKind::Aggregate => "aggregate",
                        rusty_funcs::FunctionKind::Scalar | rusty_funcs::FunctionKind::Window => {
                            "function"
                        }
                    };
                    let schema = "pg_catalog".to_owned();
                    let arg_names: Vec<String> = definition
                        .args
                        .iter()
                        .map(|type_oid| format_type_name(&self.catalog, *type_oid))
                        .collect();
                    let quoted_schema = quote_ident(&schema);
                    let quoted_name = quote_ident(definition.name);
                    let identity = format!(
                        "{quoted_schema}.{quoted_name}({})",
                        arg_names.join(", ")
                    );
                    return Ok(Some(ObjectIdentity {
                        object_type: object_type.to_owned(),
                        schema: Some(quoted_schema),
                        name: None,
                        identity,
                        names: vec![schema, definition.name.to_owned()],
                        args: arg_names,
                    }));
                }
                Ok(None)
            }
            class if class == PG_TYPE_RELATION_OID => {
                let Ok(entry) = self.catalog.type_by_oid(Oid::new(objid)) else {
                    return Ok(None);
                };
                let schema = self
                    .catalog
                    .namespace_by_oid(entry.namespace)
                    .map(|namespace| namespace.name.clone())
                    .unwrap_or_else(|_| "pg_catalog".to_owned());
                let display_name = self
                    .catalog
                    .type_name(Oid::new(objid))
                    .unwrap_or_else(|| entry.name.clone());
                let quoted_schema = quote_ident(&schema);
                let quoted_name = quote_ident(&display_name);
                Ok(Some(ObjectIdentity {
                    object_type: "type".to_owned(),
                    schema: Some(quoted_schema.clone()),
                    name: Some(quoted_name.clone()),
                    identity: format!("{quoted_schema}.{quoted_name}"),
                    names: vec![schema, display_name],
                    args: Vec::new(),
                }))
            }
            class if class == PG_DATABASE_RELATION_OID => {
                let Ok(database) = self.catalog.database_by_oid(Oid::new(objid)) else {
                    return Ok(None);
                };
                let quoted = quote_ident(&database.name);
                Ok(Some(ObjectIdentity {
                    object_type: "database".to_owned(),
                    schema: None,
                    name: Some(quoted.clone()),
                    identity: quoted,
                    names: vec![database.name.clone()],
                    args: Vec::new(),
                }))
            }
            class if class == PG_AUTHID_RELATION_OID => {
                let Ok(role) = self.catalog.role_by_oid(Oid::new(objid)) else {
                    return Ok(None);
                };
                let quoted = quote_ident(&role.name);
                Ok(Some(ObjectIdentity {
                    object_type: "role".to_owned(),
                    schema: None,
                    name: Some(quoted.clone()),
                    identity: quoted,
                    names: vec![role.name.clone()],
                    args: Vec::new(),
                }))
            }
            class if class == PG_TRIGGER_RELATION_OID => {
                let Some(trigger) = self.ddl.triggers.get(&objid) else {
                    return Ok(None);
                };
                let Ok(relation) = self.catalog.relation_by_oid(Oid::new(trigger.relation)) else {
                    return Ok(None);
                };
                let schema = self
                    .catalog
                    .namespace_by_oid(relation.namespace)
                    .map(|namespace| namespace.name.clone())
                    .unwrap_or_else(|_| "pg_catalog".to_owned());
                let quoted_schema = quote_ident(&schema);
                let quoted_relation = quote_ident(&relation.name);
                let quoted_trigger = quote_ident(&trigger.name);
                Ok(Some(ObjectIdentity {
                    object_type: "trigger".to_owned(),
                    schema: None,
                    name: None,
                    identity: format!("{quoted_trigger} on {quoted_schema}.{quoted_relation}"),
                    names: vec![schema, relation.name.clone(), trigger.name.clone()],
                    args: Vec::new(),
                }))
            }
            class if class == PG_CONSTRAINT_RELATION_OID => {
                if let Ok(constraint) = self.catalog.constraint_by_oid(Oid::new(objid)) {
                    let relation = self.catalog.relation_by_oid(constraint.relation).ok();
                    let schema = self
                        .catalog
                        .namespace_by_oid(constraint.namespace)
                        .map(|namespace| namespace.name.clone())
                        .unwrap_or_else(|_| "pg_catalog".to_owned());
                    let quoted_schema = quote_ident(&schema);
                    let relation_name = relation
                        .map(|relation| quote_ident(&relation.name))
                        .unwrap_or_else(|| "?".to_owned());
                    let quoted_name = quote_ident(&constraint.name);
                    return Ok(Some(ObjectIdentity {
                        object_type: "table constraint".to_owned(),
                        schema: Some(quoted_schema.clone()),
                        name: None,
                        identity: format!("{quoted_name} on {quoted_schema}.{relation_name}"),
                        names: vec![
                            schema,
                            relation.map(|relation| relation.name.clone()).unwrap_or_default(),
                            constraint.name.clone(),
                        ],
                        args: Vec::new(),
                    }));
                }
                if let Some(check) = self.ddl.table_checks.get(&objid) {
                    let Ok(relation) = self.catalog.relation_by_oid(Oid::new(check.relation)) else {
                        return Ok(None);
                    };
                    let schema = self
                        .catalog
                        .namespace_by_oid(Oid::new(check.namespace))
                        .map(|namespace| namespace.name.clone())
                        .unwrap_or_else(|_| "pg_catalog".to_owned());
                    let quoted_schema = quote_ident(&schema);
                    let quoted_relation = quote_ident(&relation.name);
                    let quoted_name = quote_ident(&check.name);
                    return Ok(Some(ObjectIdentity {
                        object_type: "table constraint".to_owned(),
                        schema: Some(quoted_schema.clone()),
                        name: None,
                        identity: format!("{quoted_name} on {quoted_schema}.{quoted_relation}"),
                        names: vec![schema, relation.name.clone(), check.name.clone()],
                        args: Vec::new(),
                    }));
                }
                if let Some(foreign_key) = self.ddl.foreign_keys.get(&objid) {
                    let Ok(relation) =
                        self.catalog.relation_by_oid(Oid::new(foreign_key.relation))
                    else {
                        return Ok(None);
                    };
                    let schema = self
                        .catalog
                        .namespace_by_oid(Oid::new(foreign_key.namespace))
                        .map(|namespace| namespace.name.clone())
                        .unwrap_or_else(|_| "pg_catalog".to_owned());
                    let quoted_schema = quote_ident(&schema);
                    let quoted_relation = quote_ident(&relation.name);
                    let quoted_name = quote_ident(&foreign_key.name);
                    return Ok(Some(ObjectIdentity {
                        object_type: "table constraint".to_owned(),
                        schema: Some(quoted_schema.clone()),
                        name: None,
                        identity: format!("{quoted_name} on {quoted_schema}.{quoted_relation}"),
                        names: vec![schema, relation.name.clone(), foreign_key.name.clone()],
                        args: Vec::new(),
                    }));
                }
                Ok(None)
            }
            class if class == PG_ATTRDEF_RELATION_OID => Ok(None),
            class if class == PG_EXTENSION_RELATION_OID => {
                let Some(extension) = self.ddl.extensions.get(&objid) else {
                    return Ok(None);
                };
                let quoted = quote_ident(&extension.name);
                Ok(Some(ObjectIdentity {
                    object_type: "extension".to_owned(),
                    schema: None,
                    name: Some(quoted.clone()),
                    identity: quoted,
                    names: vec![extension.name.clone()],
                    args: Vec::new(),
                }))
            }
            class if class == PG_EVENT_TRIGGER_RELATION_OID => {
                let Some(trigger) = self.ddl.event_triggers.get(&objid) else {
                    return Ok(None);
                };
                let quoted = quote_ident(&trigger.name);
                Ok(Some(ObjectIdentity {
                    object_type: "event trigger".to_owned(),
                    schema: None,
                    name: Some(quoted.clone()),
                    identity: quoted,
                    names: vec![trigger.name.clone()],
                    args: Vec::new(),
                }))
            }
            other => Err(runtime_error(
                "42704",
                format!("unsupported object class: {other}"),
            )),
        }
    }

    fn relation_identity(
        &self,
        relation: &rusty_catalog::Relation,
        objsubid: i32,
    ) -> Result<Option<ObjectIdentity>, FuncError> {
        let schema = self
            .catalog
            .namespace_by_oid(relation.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "pg_catalog".to_owned());
        let base_type = relkind_object_type(relation.relkind);
        if objsubid != 0 {
            let Ok(attribute) = relation.attribute_by_number(i16::try_from(objsubid).unwrap_or(0))
            else {
                return Ok(None);
            };
            if attribute.dropped {
                return Ok(None);
            }
            let quoted_schema = quote_ident(&schema);
            let quoted_relation = quote_ident(&relation.name);
            let quoted_column = quote_ident(&attribute.name);
            return Ok(Some(ObjectIdentity {
                object_type: format!("{base_type} column"),
                schema: Some(quoted_schema.clone()),
                name: Some(quoted_relation.clone()),
                identity: format!("{quoted_schema}.{quoted_relation}.{quoted_column}"),
                names: vec![schema, relation.name.clone(), attribute.name.clone()],
                args: Vec::new(),
            }));
        }
        let quoted_schema = quote_ident(&schema);
        let quoted_name = quote_ident(&relation.name);
        Ok(Some(ObjectIdentity {
            object_type: base_type.to_owned(),
            schema: Some(quoted_schema.clone()),
            name: Some(quoted_name.clone()),
            identity: format!("{quoted_schema}.{quoted_name}"),
            names: vec![schema, relation.name.clone()],
            args: Vec::new(),
        }))
    }

    // -- Catalog function counterparts ---------------------------------------

    fn available_extensions(&self) -> Result<Datum, FuncError> {
        let rows = crate::system_views::pg_available_extensions_rows(&self.ddl);
        let rows = rows
            .into_iter()
            .map(|row| {
                composite_row(&[
                    row[0].clone(),
                    row[1].clone(),
                    row.get(3).cloned().unwrap_or(Datum::Null),
                ])
            })
            .collect();
        Ok(Datum::Array(rows))
    }

    fn hba_file_rules(&self) -> Result<Datum, FuncError> {
        let rows = crate::system_views::pg_hba_file_rules_rows();
        let rows = rows
            .into_iter()
            .map(|row| composite_row(row.get(2..11).unwrap_or(&row)))
            .collect();
        Ok(Datum::Array(rows))
    }

    fn ident_file_mappings(&self) -> Result<Datum, FuncError> {
        let rows = crate::system_views::pg_ident_file_mappings_rows();
        let rows = rows
            .into_iter()
            .map(|row| composite_row(row.get(2..7).unwrap_or(&row)))
            .collect();
        Ok(Datum::Array(rows))
    }

    fn tablespace_databases(&self, tablespace: u32) -> Result<Datum, FuncError> {
        const PG_DEFAULT_TABLESPACE_OID: u32 = 1663;
        const PG_GLOBAL_TABLESPACE_OID: u32 = 1664;
        if tablespace == PG_GLOBAL_TABLESPACE_OID {
            return Ok(Datum::Array(Vec::new()));
        }
        if tablespace == PG_DEFAULT_TABLESPACE_OID {
            let rows = self
                .catalog
                .databases()
                .map(|database| Datum::Oid(database.oid.value()))
                .collect();
            return Ok(Datum::Array(rows));
        }
        if !self.ddl.tablespaces.contains_key(&tablespace) {
            return Ok(Datum::Array(Vec::new()));
        }
        let has_objects = self
            .catalog
            .relations()
            .any(|relation| relation.options.tablespace.value() == tablespace);
        if !has_objects {
            return Ok(Datum::Array(Vec::new()));
        }
        let current = rusty_funcs::session_context().and_then(|context| {
            self.catalog
                .database(&context.database)
                .ok()
                .map(|database| database.oid.value())
        });
        let rows = match current {
            Some(oid) => vec![Datum::Oid(oid)],
            None => self
                .catalog
                .databases()
                .map(|database| Datum::Oid(database.oid.value()))
                .collect(),
        };
        Ok(Datum::Array(rows))
    }

    fn next_oid(
        &mut self,
        relation_oid: u32,
        attname: &str,
        index_oid: u32,
    ) -> Result<Datum, FuncError> {
        if let Some(context) = rusty_funcs::session_context()
            && let Ok(role) = self.catalog.role(&context.user)
            && !role.superuser
        {
            return Err(runtime_error(
                "42501",
                "must be superuser to call pg_nextoid()",
            ));
        }
        let relation = self
            .catalog
            .relation_by_oid(Oid::new(relation_oid))
            .map_err(|_| {
                runtime_error(
                    "42P01",
                    format!("could not open relation with OID {relation_oid}"),
                )
            })?;
        if !relation.is_system() {
            return Err(runtime_error(
                "22023",
                "pg_nextoid() can only be used on system catalogs",
            ));
        }
        let attribute = relation.attribute(attname).map_err(|_| {
            runtime_error(
                "42703",
                format!(
                    "column \"{attname}\" of relation \"{}\" does not exist",
                    relation.name
                ),
            )
        })?;
        if attribute.type_oid.value() != oid::OID_OID {
            return Err(runtime_error(
                "22023",
                format!("column \"{attname}\" is not of type oid"),
            ));
        }
        if index_oid != 0 {
            let index = self
                .catalog
                .index_by_oid(Oid::new(index_oid))
                .map_err(|_| {
                    runtime_error(
                        "42P01",
                        format!("could not open relation with OID {index_oid}"),
                    )
                })?;
            if index.relation != relation.oid {
                return Err(runtime_error(
                    "22023",
                    format!(
                        "index \"{}\" does not belong to table \"{}\"",
                        index.name, relation.name
                    ),
                ));
            }
            if index.columns.len() != 1 || index.columns[0] != attribute.attnum {
                return Err(runtime_error(
                    "22023",
                    format!(
                        "index \"{}\" is not the index for column \"{}\"",
                        index.name, attname
                    ),
                ));
            }
        }
        let new_oid = self.catalog.allocate_oid().map_err(|error| {
            runtime_error("XX000", format!("could not allocate OID: {error}"))
        })?;
        self.mutations.push(CatalogMutation::ReserveOid {
            oid: new_oid.value(),
        });
        Ok(Datum::Oid(new_oid.value()))
    }

    fn hash_partition_key_count(&self, parent_oid: u32) -> Result<Datum, FuncError> {
        let relation = self
            .catalog
            .relation_by_oid(Oid::new(parent_oid))
            .map_err(|_| {
                runtime_error(
                    "42P01",
                    format!("could not open relation with OID {parent_oid}"),
                )
            })?;
        let Some(key) = &relation.partition_key else {
            return Err(runtime_error(
                "22023",
                format!("\"{}\" is not a hash partitioned table", relation.name),
            ));
        };
        if key.strategy != rusty_catalog::PartitionStrategy::Hash {
            return Err(runtime_error(
                "22023",
                format!("\"{}\" is not a hash partitioned table", relation.name),
            ));
        }
        Ok(Datum::Int4(i32::try_from(key.columns.len()).unwrap_or(i32::MAX)))
    }

    fn function_source(&self, function_oid: u32) -> Result<(String, String, String), FuncError> {
        if let Some(meta) = self.ddl.functions.get(&function_oid) {
            let source = meta
                .body
                .clone()
                .unwrap_or_else(|| meta.entry.source.clone());
            return Ok((meta.language.clone(), source, meta.entry.name.clone()));
        }
        if let Ok(entry) = self.catalog.function_by_oid(Oid::new(function_oid)) {
            return Ok(("sql".to_owned(), entry.source.clone(), entry.name.clone()));
        }
        if let Some(definition) = builtin_registry().get_by_oid(function_oid) {
            return Ok((
                "internal".to_owned(),
                definition.name.to_owned(),
                definition.name.to_owned(),
            ));
        }
        Err(runtime_error(
            "42883",
            format!("function with OID {function_oid} does not exist"),
        ))
    }

    fn validate_sql_function(&self, function_oid: u32) -> Result<Datum, FuncError> {
        let (language, source, name) = self.function_source(function_oid)?;
        if !language.eq_ignore_ascii_case("sql") {
            return Err(runtime_error(
                "42501",
                format!(
                    "language validation function called for function \"{name}\" with language \"{language}\""
                ),
            ));
        }
        match rusty_sql::parse_sql(&source) {
            Ok(_) => Ok(Datum::Null),
            Err(error) => Err(runtime_error(
                "42601",
                format!("syntax error in SQL function \"{name}\": {error}"),
            )),
        }
    }

    fn validate_internal_function(&self, function_oid: u32) -> Result<Datum, FuncError> {
        let (language, source, name) = self.function_source(function_oid)?;
        if !language.eq_ignore_ascii_case("internal") {
            return Err(runtime_error(
                "42501",
                format!(
                    "language validation function called for function \"{name}\" with language \"{language}\""
                ),
            ));
        }
        if !builtin_registry()
            .iter()
            .any(|definition| definition.name == source)
        {
            return Err(runtime_error(
                "42704",
                format!("there is no built-in function named \"{source}\""),
            ));
        }
        Ok(Datum::Null)
    }

    fn validate_c_function(&self, function_oid: u32) -> Result<Datum, FuncError> {
        let _ = self.function_source(function_oid)?;
        Err(runtime_error("0A000", "C functions are not supported"))
    }

    fn am_validate(&self, oid_value: u32) -> Result<Datum, FuncError> {
        let target = Oid::new(oid_value);
        if let Ok(index) = self.catalog.index_by_oid(target) {
            let known = ACCESS_METHODS.iter().any(|method| {
                method.oid == index.access_method && method.amtype == 'i'
            });
            if known {
                return Ok(Datum::Bool(true));
            }
            return Err(runtime_error(
                "42704",
                format!(
                    "access method with OID {} does not exist",
                    index.access_method.value()
                ),
            ));
        }
        if let Some(method) = ACCESS_METHODS.iter().find(|method| method.oid == target) {
            return Ok(Datum::Bool(method.amtype == 'i'));
        }
        if let Some(method_oid) = opclass_access_method(oid_value)
            && ACCESS_METHODS
                .iter()
                .any(|method| method.oid.value() == method_oid && method.amtype == 'i')
        {
            return Ok(Datum::Bool(true));
        }
        Err(runtime_error(
            "42704",
            format!("access method with OID {oid_value} does not exist"),
        ))
    }

    // -- File settings -------------------------------------------------------

    fn show_all_file_settings(&self) -> Result<Datum, FuncError> {
        let Some(directory) = rusty_funcs::data_directory() else {
            return Ok(Datum::Array(Vec::new()));
        };
        let mut rows = Vec::new();
        let mut seqno = 1i32;
        for file_name in ["postgresql.conf", "postgresql.auto.conf"] {
            let path = Path::new(&directory).join(file_name);
            let contents = match fs::read_to_string(&path) {
                Ok(contents) => contents,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };
            let display = path.to_string_lossy().into_owned();
            for (index, raw) in contents.lines().enumerate() {
                let line_number = i32::try_from(index + 1).unwrap_or(i32::MAX);
                let line = strip_config_comment(raw).trim();
                if line.is_empty() {
                    continue;
                }
                let current_seqno = seqno;
                seqno += 1;
                let Some((name, value)) = line.split_once('=') else {
                    rows.push(composite_row(&[
                        Datum::Text(display.clone()),
                        Datum::Int4(line_number),
                        Datum::Int4(current_seqno),
                        Datum::Null,
                        Datum::Null,
                        Datum::Bool(false),
                        Datum::Text(format!(
                            "syntax error in file \"{display}\" line {line_number}"
                        )),
                    ]));
                    continue;
                };
                let name = name.trim().to_ascii_lowercase();
                let value = unquote_config_value(value.trim());
                let result = GucMap::with_defaults().set(&name, &value, GucSource::CommandLine);
                let (applied, error) = match result {
                    Ok(()) => (true, None),
                    Err(error) => (false, Some(error.to_string())),
                };
                rows.push(composite_row(&[
                    Datum::Text(display.clone()),
                    Datum::Int4(line_number),
                    Datum::Int4(current_seqno),
                    Datum::Text(name),
                    Datum::Text(value),
                    Datum::Bool(applied),
                    error.map_or(Datum::Null, Datum::Text),
                ]));
            }
        }
        Ok(Datum::Array(rows))
    }

    // -- Commit timestamps ---------------------------------------------------

    fn commit_timestamp(&self, xid: u32) -> Result<Datum, FuncError> {
        match self.commit_ts.commit_timestamp(TransactionId::from_u32(xid)) {
            CommitTimestamp::Committed(micros) => Ok(Datum::TimestampTz(unix_micros_to_timestamptz(
                micros,
            ))),
            CommitTimestamp::Aborted | CommitTimestamp::InProgress => Ok(Datum::Null),
        }
    }

    fn commit_timestamp_origin(&self, xid: u32) -> Result<Datum, FuncError> {
        match self.commit_ts.commit_timestamp(TransactionId::from_u32(xid)) {
            CommitTimestamp::Committed(micros) => Ok(Datum::Array(vec![composite_row(&[
                Datum::TimestampTz(unix_micros_to_timestamptz(micros)),
                Datum::Oid(0),
            ])])),
            CommitTimestamp::Aborted | CommitTimestamp::InProgress => Ok(Datum::Array(vec![
                composite_row(&[Datum::Null, Datum::Null]),
            ])),
        }
    }
}

/// Returns the process-wide built-in function registry.
fn builtin_registry() -> &'static rusty_funcs::Registry {
    static BUILTINS: std::sync::OnceLock<rusty_funcs::Registry> = std::sync::OnceLock::new();
    BUILTINS.get_or_init(rusty_funcs::Registry::bootstrap)
}

/// Returns the access-method OID of one of the built-in `pg_opclass` rows
/// exposed by the virtual `pg_opclass` view, or `None` for any other OID.
fn opclass_access_method(oid_value: u32) -> Option<u32> {
    const OPCLASS_TYPE_COUNT: u32 = 11;
    const BTREE_OPCLASS_BASE: u32 = 9_300;
    const HASH_OPCLASS_BASE: u32 = BTREE_OPCLASS_BASE + OPCLASS_TYPE_COUNT;
    const GIN_OPCLASS_BASE: u32 = 9_600;
    if (BTREE_OPCLASS_BASE..HASH_OPCLASS_BASE).contains(&oid_value) {
        return rusty_catalog::access_method_oid("btree").map(Oid::value);
    }
    if (HASH_OPCLASS_BASE..HASH_OPCLASS_BASE + OPCLASS_TYPE_COUNT).contains(&oid_value) {
        return rusty_catalog::access_method_oid("hash").map(Oid::value);
    }
    if (GIN_OPCLASS_BASE..GIN_OPCLASS_BASE + 4).contains(&oid_value) {
        return rusty_catalog::access_method_oid("gin").map(Oid::value);
    }
    None
}

/// Builds one composite text row.
fn composite_row(fields: &[Datum]) -> Datum {
    Datum::Text(rusty_types::composite::format(fields))
}

/// Formats a relation name as `schema.name` for error messages.
fn format_qualified(catalog: &Catalog, relation: &rusty_catalog::Relation) -> String {
    catalog
        .namespace_by_oid(relation.namespace)
        .map(|namespace| format!("{}.{}", namespace.name, relation.name))
        .unwrap_or_else(|_| relation.name.clone())
}

/// Builds an error with an explicit SQLSTATE.
fn runtime_error(sqlstate: &'static str, message: impl Into<String>) -> FuncError {
    FuncError::Runtime {
        sqlstate,
        message: message.into(),
    }
}

/// Validates an extension name like `check_valid_extension_name`.
fn validate_extension_name(name: &str) -> Result<(), FuncError> {
    if name.is_empty() {
        return Err(runtime_error(
            "22023",
            "invalid extension name: \"\"",
        ));
    }
    if name.contains("--") {
        return Err(runtime_error(
            "22023",
            format!("invalid extension name: \"{name}\""),
        ));
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Err(runtime_error(
            "22023",
            format!("invalid extension name: \"{name}\""),
        ));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(runtime_error(
            "22023",
            format!("invalid extension name: \"{name}\""),
        ));
    }
    Ok(())
}

/// Checks that the current user may modify statistics for a relation.
fn check_stats_privilege(
    catalog: &Catalog,
    relation_oid: u32,
    relation_name: &str,
) -> Result<(), FuncError> {
    let Some(context) = rusty_funcs::session_context() else {
        return Ok(());
    };
    let Ok(role) = catalog.role(&context.user) else {
        return Ok(());
    };
    let allowed = catalog
        .has_privilege(
            role.oid,
            ObjectAddress::new(PG_CLASS_RELATION, Oid::new(relation_oid)),
            Privilege::Maintain,
        )
        .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err(runtime_error(
            "42501",
            format!("permission denied for table {relation_name}"),
        ))
    }
}

/// Returns the fallback type description for a supported catalog class, or
/// an error for an unsupported class.
fn fallback_object_type(classid: u32) -> Result<&'static str, FuncError> {
    match classid {
        class if class == PG_CLASS_RELATION_OID => Ok("relation"),
        class if class == PG_NAMESPACE_RELATION_OID => Ok("schema"),
        class if class == PG_PROC_RELATION_OID => Ok("routine"),
        class if class == PG_TYPE_RELATION_OID => Ok("type"),
        class if class == PG_DATABASE_RELATION_OID => Ok("database"),
        class if class == PG_AUTHID_RELATION_OID => Ok("role"),
        class if class == PG_TRIGGER_RELATION_OID => Ok("trigger"),
        class if class == PG_CONSTRAINT_RELATION_OID => Ok("constraint"),
        class if class == PG_ATTRDEF_RELATION_OID => Ok("default value"),
        class if class == PG_EXTENSION_RELATION_OID => Ok("extension"),
        class if class == PG_EVENT_TRIGGER_RELATION_OID => Ok("event trigger"),
        other => Err(runtime_error(
            "42704",
            format!("unsupported object class: {other}"),
        )),
    }
}

/// Maps a relation kind to the `pg_identify_object` type name.
fn relkind_object_type(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table | RelKind::PartitionedTable => "table",
        RelKind::Index | RelKind::PartitionedIndex => "index",
        RelKind::Sequence => "sequence",
        RelKind::ToastTable => "toast table",
        RelKind::View => "view",
        RelKind::MaterializedView => "materialized view",
        RelKind::CompositeType => "composite type",
        RelKind::ForeignTable => "foreign table",
    }
}

/// Normalizes one identifier as SQL would for an unquoted name.
fn normalize_identifier(name: &str) -> String {
    Ident::parse(name)
        .map(|ident| ident.into_string())
        .unwrap_or_else(|_| name.trim().trim_matches('"').to_owned())
}

/// Splits an optionally schema-qualified name list of length one or two.
fn split_relation_name(names: &[String]) -> Result<(Option<String>, String), FuncError> {
    match names.len() {
        1 => Ok((None, names[0].clone())),
        2 => Ok((Some(names[0].clone()), names[1].clone())),
        _ => Err(runtime_error(
            "22023",
            "name list length must be between 1 and 2",
        )),
    }
}

/// Returns the single name of an object name list.
fn single_name(names: &[String]) -> Result<String, FuncError> {
    match names {
        [name] => Ok(name.clone()),
        _ => Err(runtime_error(
            "22023",
            "name list length must be exactly 1",
        )),
    }
}

/// Formats a type OID as the SQL type name used in function identities.
fn format_type_name(catalog: &Catalog, type_oid: u32) -> String {
    catalog
        .type_name(Oid::new(type_oid))
        .unwrap_or_else(|| rusty_funcs::type_name(type_oid).to_owned())
}

/// Resolves a SQL type name to a type OID for `pg_get_object_address`.
fn resolve_type_oid(catalog: &Catalog, name: &str) -> Option<u32> {
    let trimmed = name.trim();
    if let Some(base) = trimmed.strip_suffix("[]") {
        let element = resolve_type_oid(catalog, base)?;
        return rusty_types::typeio::array_type_oid(element);
    }
    let normalized = trimmed
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let builtin = match normalized.as_str() {
        "bool" | "boolean" => Some(oid::OID_BOOL),
        "int2" | "smallint" => Some(oid::OID_INT2),
        "int4" | "int" | "integer" => Some(oid::OID_INT4),
        "int8" | "bigint" => Some(oid::OID_INT8),
        "float4" | "real" => Some(oid::OID_FLOAT4),
        "float8" | "double precision" | "double" => Some(oid::OID_FLOAT8),
        "numeric" | "decimal" => Some(oid::OID_NUMERIC),
        "text" => Some(oid::OID_TEXT),
        "name" => Some(oid::OID_NAME),
        "oid" => Some(oid::OID_OID),
        "char" | "\"char\"" => Some(oid::OID_CHAR),
        "bpchar" | "character" => Some(oid::OID_BPCHAR),
        "varchar" | "character varying" => Some(oid::OID_VARCHAR),
        "bytea" => Some(oid::OID_BYTEA),
        "date" => Some(oid::OID_DATE),
        "time" | "time without time zone" => Some(oid::OID_TIME),
        "timetz" | "time with time zone" => Some(oid::OID_TIMETZ),
        "timestamp" | "timestamp without time zone" => Some(oid::OID_TIMESTAMP),
        "timestamptz" | "timestamp with time zone" => Some(oid::OID_TIMESTAMPTZ),
        "interval" => Some(oid::OID_INTERVAL),
        "json" => Some(oid::OID_JSON),
        "jsonb" => Some(oid::OID_JSONB),
        "uuid" => Some(oid::OID_UUID),
        "inet" => Some(oid::OID_INET),
        "cidr" => Some(oid::OID_CIDR),
        "macaddr" => Some(oid::OID_MACADDR),
        "money" => Some(oid::OID_MONEY),
        "xml" => Some(oid::OID_XML),
        "regclass" => Some(oid::OID_REGCLASS),
        "regtype" => Some(oid::OID_REGTYPE),
        "regproc" => Some(oid::OID_REGPROC),
        "regprocedure" => Some(oid::OID_REGPROCEDURE),
        "regoper" => Some(oid::OID_REGOPER),
        "regoperator" => Some(oid::OID_REGOPERATOR),
        "regconfig" => Some(oid::OID_REGCONFIG),
        "regdictionary" => Some(oid::OID_REGDICTIONARY),
        "regnamespace" => Some(oid::OID_REGNAMESPACE),
        "regrole" => Some(oid::OID_REGROLE),
        "void" => Some(oid::OID_VOID),
        _ => None,
    };
    if builtin.is_some() {
        return builtin;
    }
    if let Some((schema, type_name)) = trimmed.rsplit_once('.') {
        let namespace = catalog.namespace(schema).ok()?;
        let entry = catalog.type_in(namespace.oid, type_name).ok()?;
        return Some(entry.oid.value());
    }
    catalog.type_entry(trimmed).ok().map(|entry| entry.oid.value())
}

/// Removes a `#` comment outside single quotes.
fn strip_config_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if in_quotes => escaped = true,
            '\'' if in_quotes => in_quotes = false,
            '\'' => in_quotes = true,
            '#' if !in_quotes => return &line[..index],
            _ => {}
        }
    }
    line
}

/// Removes surrounding single quotes from a config value and unescapes
/// doubled quotes.
fn unquote_config_value(value: &str) -> String {
    if let Some(inner) = value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')) {
        inner.replace("''", "'")
    } else if value.contains('\'') {
        // Return a malformed value unchanged so validation reports an error.
        value.to_owned()
    } else {
        value.to_owned()
    }
}

/// Converts microseconds since the Unix epoch to a `timestamptz` datum.
fn unix_micros_to_timestamptz(micros: u64) -> rusty_types::datetime::TimestampTz {
    let pg_micros = i64::try_from(micros)
        .unwrap_or(i64::MAX)
        .saturating_sub(POSTGRES_EPOCH_UNIX_SECONDS.saturating_mul(1_000_000));
    rusty_types::datetime::TimestampTz::from_micros(pg_micros)
}
