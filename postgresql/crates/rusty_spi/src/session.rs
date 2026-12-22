//! [`SpiSession`]: the SPI implementation that runs SQL on the real engine.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rusty_catalog::oid::{BOOTSTRAP_SUPERUSER, OID_ANY, OID_UNKNOWN};
use rusty_catalog::{Attribute, Catalog, Oid, RelKind};
use rusty_exec::{Batch, ExecConfig, Executor};
use rusty_mvcc::{CommandId, Snapshot, TransactionId};
use rusty_planner::plan::Plan;
use rusty_planner::query::Query;
use rusty_plpgsql::{Spi, SpiPlan, SpiResult, SpiSavepoint};
use rusty_sql::ast::Statement;
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::error::SpiBridgeError;
use crate::heap_store::{
    HeapProvider, HeapSink, HeapStore, backup_relation, relation_path, restore_relation,
};
use crate::state::{SavepointState, StatementState, TransactionState};

/// Key used to cache a prepared statement.
type PlanKey = (String, Vec<u32>, u64);

/// The session programming interface over heap storage.
///
/// A session owns a catalog, the heap files of its relations, the MVCC state
/// of one transaction and a cache of prepared statements. It implements
/// [`Spi`], so a compiled PL/pgSQL function can run SQL through it, and adds
/// savepoint, diagnostics and function-calling helpers on top.
///
/// Relations are created with [`SpiSession::create_table`]; their heap files
/// live under `<data_dir>/base/<oid>`.
pub struct SpiSession {
    data_dir: PathBuf,
    catalog: Catalog,
    paths: HashMap<u32, PathBuf>,
    relations: std::collections::BTreeMap<u32, rusty_heap::HeapTable>,
    txn: TransactionState,
    savepoints: Vec<SavepointState>,
    next_savepoint: u64,
    plans: HashMap<PlanKey, Vec<Option<Plan>>>,
    last: Option<StatementState>,
    generation: u64,
    batch_size: usize,
}

impl SpiSession {
    /// Opens a session whose heap relations live under `data_dir`.
    ///
    /// The directory is created if needed and the catalog is bootstrapped
    /// with the standard namespaces, roles and types.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the directory cannot be created or
    /// the catalog cannot be bootstrapped.
    pub fn new(data_dir: impl Into<PathBuf>) -> Result<Self, SpiBridgeError> {
        let data_dir = data_dir.into();
        std::fs::create_dir_all(&data_dir)?;
        let catalog = Catalog::bootstrap()?;
        Ok(Self {
            data_dir,
            catalog,
            paths: HashMap::new(),
            relations: std::collections::BTreeMap::new(),
            txn: TransactionState::new(),
            savepoints: Vec::new(),
            next_savepoint: 0,
            plans: HashMap::new(),
            last: None,
            generation: 0,
            batch_size: rusty_exec::DEFAULT_BATCH_SIZE,
        })
    }

    /// Returns the session's catalog.
    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Returns mutable access to the session's catalog.
    pub fn catalog_mut(&mut self) -> &mut Catalog {
        self.generation = self.generation.wrapping_add(1);
        &mut self.catalog
    }

    /// Returns the heap storage directory.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Sets the executor's target batch size.
    pub fn set_batch_size(&mut self, batch_size: usize) {
        self.batch_size = batch_size.max(1);
    }

    /// Creates a table with the given columns in the `public` namespace.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the catalog entry or heap file cannot
    /// be created.
    pub fn create_table(
        &mut self,
        name: &str,
        columns: &[(&str, u32)],
    ) -> Result<Oid, SpiBridgeError> {
        let namespace = self.catalog.namespace("public")?.oid;
        let oid =
            self.catalog
                .create_relation(namespace, name, RelKind::Table, BOOTSTRAP_SUPERUSER)?;
        for (index, (column, type_oid)) in columns.iter().enumerate() {
            let attnum = i16::try_from(index + 1).map_err(|_| {
                SpiBridgeError::Internal(format!("relation \"{name}\" has too many columns"))
            })?;
            let attribute = Attribute::new(column, Oid::from(*type_oid), attnum)?;
            self.catalog.add_attribute(oid, attribute)?;
        }
        let path = relation_path(&self.data_dir, oid);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let table = rusty_heap::HeapTable::create(&path)?;
        self.relations.insert(oid.value(), table);
        self.paths.insert(oid.value(), path);
        self.generation = self.generation.wrapping_add(1);
        Ok(oid)
    }

    /// Resolves a relation name to its catalog OID.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] with SQLSTATE `42P01` when the relation
    /// does not exist.
    pub fn relation_oid(&self, name: &str) -> Result<Oid, SpiBridgeError> {
        self.catalog
            .relation(name)
            .map(|relation| relation.oid)
            .map_err(|_| {
                SpiBridgeError::Planner(rusty_planner::PlannerError::undefined_table(name))
            })
    }

    /// Returns the current transaction id, if one has been assigned.
    #[must_use]
    pub fn transaction_xid(&self) -> Option<TransactionId> {
        self.txn.xid
    }

    /// Returns the current command id.
    #[must_use]
    pub fn command_id(&self) -> CommandId {
        self.txn.command_id
    }

    /// Returns the snapshot of the current command.
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.txn.snapshot
    }

    /// Returns the outcome of the most recent statement.
    #[must_use]
    pub fn last_statement(&self) -> Option<&StatementState> {
        self.last.as_ref()
    }

    /// Returns the affected-row count of the most recent statement.
    #[must_use]
    pub fn row_count(&self) -> u64 {
        self.last.as_ref().map_or(0, |state| state.row_count)
    }

    /// Returns the command tag of the most recent statement.
    #[must_use]
    pub fn command_tag(&self) -> &str {
        self.last
            .as_ref()
            .map_or("", |state| state.command_tag.as_str())
    }

    /// Returns the SQLSTATE of the most recent failure.
    #[must_use]
    pub fn last_sqlstate(&self) -> Option<&str> {
        self.last
            .as_ref()
            .and_then(|state| state.sqlstate.as_deref())
    }

    /// Returns the message of the most recent failure.
    #[must_use]
    pub fn last_message(&self) -> Option<&str> {
        self.last
            .as_ref()
            .and_then(|state| state.message.as_deref())
    }

    /// Returns the number of open savepoints.
    #[must_use]
    pub fn savepoint_depth(&self) -> usize {
        self.savepoints.len()
    }

    /// Commits the current transaction.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the commit log cannot be updated or a
    /// savepoint backup cannot be removed.
    pub fn commit(&mut self) -> Result<(), SpiBridgeError> {
        self.clear_savepoints()?;
        self.txn.commit()?;
        Ok(())
    }

    /// Aborts the current transaction.
    ///
    /// Rows written by the transaction stay in the heap marked aborted and
    /// become invisible to later snapshots.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the commit log cannot be updated or a
    /// savepoint backup cannot be removed.
    pub fn rollback(&mut self) -> Result<(), SpiBridgeError> {
        self.clear_savepoints()?;
        self.txn.abort()?;
        Ok(())
    }

    /// Prepares, binds and runs `sql`, returning its result.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] carrying the SQLSTATE of any parse,
    /// planning, binding or execution failure.
    pub fn run(&mut self, sql: &str, params: &[Datum]) -> Result<SpiResult, SpiBridgeError> {
        let result = self
            .prepare_impl(sql, &[])
            .and_then(|plan| self.execute_impl(&plan, params));
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn prepare_impl(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiBridgeError> {
        let key: PlanKey = (sql.to_owned(), param_types.to_vec(), self.generation);
        if !self.plans.contains_key(&key) {
            let statements = rusty_sql::parse_sql(sql).map_err(|error| SpiBridgeError::Parse {
                message: error.message.clone(),
                position: error.position,
            })?;
            if statements.is_empty() {
                return Err(SpiBridgeError::Parse {
                    message: "query string is empty".to_owned(),
                    position: 0,
                });
            }
            let mut prepared = Vec::with_capacity(statements.len());
            for statement in statements {
                prepared.push(self.plan_statement(&statement)?);
            }
            self.plans.insert(key, prepared);
        }
        Ok(SpiPlan::new(sql, param_types.to_vec()))
    }

    fn plan_statement(&self, statement: &Statement) -> Result<Option<Plan>, SpiBridgeError> {
        match statement {
            Statement::Empty(_) => Ok(None),
            Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => {
                let query: Query = rusty_planner::analyze(&self.catalog, statement)?;
                let plan = rusty_planner::plan_query(&query, &self.catalog)?;
                Ok(Some(plan))
            }
            other => Err(SpiBridgeError::Unsupported(format!(
                "statement is not supported by the SPI bridge: {}",
                statement_name(other)
            ))),
        }
    }

    fn execute_impl(
        &mut self,
        plan: &SpiPlan,
        params: &[Datum],
    ) -> Result<SpiResult, SpiBridgeError> {
        let key: PlanKey = (plan.sql.clone(), plan.param_types.clone(), self.generation);
        if !self.plans.contains_key(&key) {
            self.prepare_impl(&plan.sql, &plan.param_types)?;
        }
        let prepared =
            self.plans.get(&key).cloned().ok_or_else(|| {
                SpiBridgeError::Internal("prepared statement vanished".to_owned())
            })?;
        let bound = self.bind_params(&plan.param_types, params)?;
        let mut last = SpiResult::default();
        for statement in prepared {
            match statement {
                None => last = SpiResult::new(Vec::new(), ""),
                Some(plan) => last = self.run_plan(&plan, &bound)?,
            }
        }
        Ok(last)
    }

    fn bind_params(
        &self,
        param_types: &[u32],
        params: &[Datum],
    ) -> Result<Vec<Datum>, SpiBridgeError> {
        if !param_types.is_empty() && param_types.len() != params.len() {
            return Err(SpiBridgeError::Arity {
                expected: param_types.len(),
                actual: params.len(),
            });
        }
        let mut bound = Vec::with_capacity(params.len());
        for (index, value) in params.iter().enumerate() {
            let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
            let declared = param_types.get(index).copied().unwrap_or(OID_INVALID);
            bound.push(coerce_parameter(number, declared, value)?);
        }
        Ok(bound)
    }

    fn run_plan(&mut self, plan: &Plan, params: &[Datum]) -> Result<SpiResult, SpiBridgeError> {
        let is_write = matches!(plan, Plan::Insert(_) | Plan::Update(_) | Plan::Delete(_));
        let xid = if is_write {
            self.txn.ensure_xid()?
        } else {
            self.txn.xid.unwrap_or(TransactionId::INVALID)
        };
        let command_id = self.txn.advance_command();
        let snapshot = self.txn.snapshot.clone();
        let sink_oid = match plan {
            Plan::Insert(node) => Some(node.relation_oid),
            Plan::Update(node) => Some(node.relation_oid),
            Plan::Delete(node) => Some(node.relation_oid),
            _ => None,
        };
        match self.run_executor(plan, params, &snapshot, xid, command_id, sink_oid) {
            Ok((batches, counts)) => {
                let rows = batch_rows(&batches);
                let (command_tag, row_count) = match plan {
                    Plan::Insert(_) => (format!("INSERT 0 {}", counts.inserted), counts.inserted),
                    Plan::Update(_) => (format!("UPDATE {}", counts.updated), counts.updated),
                    Plan::Delete(_) => (format!("DELETE {}", counts.deleted), counts.deleted),
                    _ => {
                        let count = rows.len() as u64;
                        (format!("SELECT {count}"), count)
                    }
                };
                self.last = Some(StatementState::success(command_tag.clone(), row_count));
                Ok(SpiResult::new(rows, command_tag))
            }
            Err(error) => {
                let error = normalize_error(error, params.len());
                self.last = Some(StatementState::failure(
                    error.sqlstate().to_owned(),
                    error.message(),
                ));
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_executor(
        &mut self,
        plan: &Plan,
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        sink_oid: Option<Oid>,
    ) -> Result<(Vec<Batch>, Counts), SpiBridgeError> {
        let relations = std::mem::take(&mut self.relations);
        let clog = std::mem::replace(&mut self.txn.clog, rusty_mvcc::Clog::in_memory());
        let paths = std::mem::take(&mut self.paths);
        let store = std::rc::Rc::new(std::cell::RefCell::new(HeapStore {
            paths,
            relations,
            clog,
            snapshot: snapshot.clone(),
            xid,
            command_id,
            sink_oid: sink_oid.unwrap_or(Oid::INVALID),
            consumed: BTreeSet::new(),
            inserted: 0,
            updated: 0,
            deleted: 0,
        }));
        let outcome = self.execute_with_store(plan, params, &store, sink_oid);
        let heap = match std::rc::Rc::try_unwrap(store) {
            Ok(cell) => cell.into_inner(),
            Err(_) => {
                return Err(SpiBridgeError::Internal(
                    "executor kept a reference to the heap store".to_owned(),
                ));
            }
        };
        self.relations = heap.relations;
        self.paths = heap.paths;
        self.txn.clog = heap.clog;
        let counts = Counts {
            inserted: heap.inserted,
            updated: heap.updated,
            deleted: heap.deleted,
        };
        let batches = outcome?;
        Ok((batches, counts))
    }

    fn execute_with_store(
        &self,
        plan: &Plan,
        params: &[Datum],
        store: &std::rc::Rc<std::cell::RefCell<HeapStore>>,
        sink_oid: Option<Oid>,
    ) -> Result<Vec<Batch>, SpiBridgeError> {
        let mut executor = Executor::with_config(ExecConfig {
            batch_size: self.batch_size,
            work_mem: None,
            snapshot: self.txn.snapshot.clone(),
        });
        executor.set_params(params.to_vec());
        let mut oids = BTreeSet::new();
        collect_relation_oids(plan, &mut oids);
        for oid in oids {
            let relation_oid = Oid::new(oid);
            let schema = self.relation_schema(relation_oid)?;
            executor.register_provider(
                relation_oid,
                HeapProvider {
                    store: std::rc::Rc::clone(store),
                    oid: relation_oid,
                    schema,
                },
            );
        }
        if let Some(oid) = sink_oid {
            let schema = self.relation_schema(oid)?;
            executor.register_sink(
                oid,
                HeapSink {
                    store: std::rc::Rc::clone(store),
                    schema,
                },
            );
        }
        let batches = executor.execute(plan)?;
        drop(executor);
        Ok(batches)
    }

    fn relation_schema(
        &self,
        relation_oid: Oid,
    ) -> Result<Vec<rusty_planner::plan::PlanColumn>, SpiBridgeError> {
        let relation = self.catalog.relation_by_oid(relation_oid)?;
        Ok(relation
            .visible_attributes()
            .map(|attribute| {
                rusty_planner::plan::PlanColumn::new(
                    attribute.name.clone(),
                    attribute.type_oid.value(),
                )
            })
            .collect())
    }

    fn savepoint_impl(&mut self) -> Result<SpiSavepoint, SpiBridgeError> {
        self.next_savepoint = self.next_savepoint.wrapping_add(1);
        let id = self.next_savepoint;
        let backup = self.data_dir.join(format!("spi_savepoint_{id}"));
        std::fs::create_dir_all(&backup)?;
        for table in self.relations.values_mut() {
            table.flush()?;
        }
        for (oid, path) in &self.paths {
            backup_relation(path, Oid::new(*oid), &backup)?;
        }
        self.savepoints.push(SavepointState {
            command_id: self.txn.command_id,
            snapshot: self.txn.snapshot.clone(),
            backup,
        });
        Ok(SpiSavepoint(id))
    }

    fn rollback_to_impl(&mut self, savepoint: SpiSavepoint) -> Result<(), SpiBridgeError> {
        let index = usize::try_from(savepoint.0).unwrap_or(0);
        if index == 0 || index > self.savepoints.len() {
            return Ok(());
        }
        let (backup, command_id, snapshot) = {
            let target = &self.savepoints[index - 1];
            (
                target.backup.clone(),
                target.command_id,
                target.snapshot.clone(),
            )
        };
        self.relations.clear();
        for (oid, path) in &self.paths {
            restore_relation(path, Oid::new(*oid), &backup)?;
        }
        while self.savepoints.len() > index {
            let removed = self
                .savepoints
                .pop()
                .ok_or_else(|| SpiBridgeError::Internal("savepoint stack underflow".to_owned()))?;
            remove_dir(&removed.backup)?;
        }
        self.txn.command_id = command_id;
        self.txn.snapshot = snapshot;
        Ok(())
    }

    fn release_impl(&mut self, savepoint: SpiSavepoint) -> Result<(), SpiBridgeError> {
        let index = usize::try_from(savepoint.0).unwrap_or(0);
        if index == 0 || index > self.savepoints.len() {
            return Ok(());
        }
        while self.savepoints.len() >= index {
            let removed = self
                .savepoints
                .pop()
                .ok_or_else(|| SpiBridgeError::Internal("savepoint stack underflow".to_owned()))?;
            remove_dir(&removed.backup)?;
        }
        Ok(())
    }

    fn clear_savepoints(&mut self) -> Result<(), SpiBridgeError> {
        while let Some(savepoint) = self.savepoints.pop() {
            remove_dir(&savepoint.backup)?;
        }
        Ok(())
    }

    fn record_error(&mut self, error: &SpiBridgeError) {
        self.last = Some(StatementState::failure(
            error.sqlstate().to_owned(),
            error.message(),
        ));
    }
}

impl Spi for SpiSession {
    fn prepare(
        &mut self,
        sql: &str,
        param_types: &[u32],
    ) -> Result<SpiPlan, rusty_plpgsql::SpiError> {
        match self.prepare_impl(sql, param_types) {
            Ok(plan) => Ok(plan),
            Err(error) => {
                self.record_error(&error);
                Err(error.into())
            }
        }
    }

    fn execute(
        &mut self,
        plan: &SpiPlan,
        params: &[Datum],
    ) -> Result<SpiResult, rusty_plpgsql::SpiError> {
        match self.execute_impl(plan, params) {
            Ok(result) => Ok(result),
            Err(error) => {
                self.record_error(&error);
                Err(error.into())
            }
        }
    }

    fn execute_dynamic(
        &mut self,
        sql: &str,
        params: &[Datum],
    ) -> Result<SpiResult, rusty_plpgsql::SpiError> {
        match self
            .prepare_impl(sql, &[])
            .and_then(|plan| self.execute_impl(&plan, params))
        {
            Ok(result) => Ok(result),
            Err(error) => {
                self.record_error(&error);
                Err(error.into())
            }
        }
    }

    fn savepoint(&mut self) -> SpiSavepoint {
        match self.savepoint_impl() {
            Ok(savepoint) => savepoint,
            Err(error) => {
                self.record_error(&error);
                SpiSavepoint(0)
            }
        }
    }

    fn rollback_to(&mut self, savepoint: SpiSavepoint) {
        if let Err(error) = self.rollback_to_impl(savepoint) {
            self.record_error(&error);
        }
    }

    fn release(&mut self, savepoint: SpiSavepoint) {
        if let Err(error) = self.release_impl(savepoint) {
            self.record_error(&error);
        }
    }
}

/// Row counts produced by a modification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    inserted: u64,
    updated: u64,
    deleted: u64,
}

/// Collects the relation OIDs a plan scans.
fn collect_relation_oids(plan: &Plan, out: &mut BTreeSet<u32>) {
    if let Plan::SeqScan(scan) = plan {
        out.insert(scan.relation_oid.value());
    }
    for child in plan.children() {
        collect_relation_oids(child, out);
    }
}

/// Flattens executor batches into rows.
fn batch_rows(batches: &[Batch]) -> Vec<Vec<Datum>> {
    let mut rows = Vec::new();
    for batch in batches {
        rows.extend(batch.rows());
    }
    rows
}

/// Turns the executor's missing-parameter error into a PostgreSQL
/// `undefined_parameter` error.
fn normalize_error(error: SpiBridgeError, actual: usize) -> SpiBridgeError {
    if let SpiBridgeError::Execution(rusty_exec::ExecError::Plan(message)) = &error {
        if let Some(rest) = message.strip_prefix("no value supplied for parameter $") {
            if let Ok(number) = rest.parse::<usize>() {
                return SpiBridgeError::Arity {
                    expected: number,
                    actual,
                };
            }
        }
    }
    error
}

/// Removes a savepoint backup directory, tolerating its absence.
fn remove_dir(path: &Path) -> Result<(), SpiBridgeError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SpiBridgeError::Io(error)),
    }
}

/// Coerces one bound parameter to its declared type.
fn coerce_parameter(number: u32, declared: u32, value: &Datum) -> Result<Datum, SpiBridgeError> {
    if value.is_null()
        || declared == OID_INVALID
        || declared == OID_UNKNOWN.value()
        || declared == OID_ANY.value()
    {
        return Ok(value.clone());
    }
    if value.type_oid() == declared {
        return Ok(value.clone());
    }
    rusty_funcs::cast(value, declared).map_err(|error| SpiBridgeError::Parameter {
        number,
        message: format!(
            "cannot be converted to type {}: {error}",
            type_name(declared)
        ),
    })
}

/// Returns a readable name for a type OID.
fn type_name(oid: u32) -> String {
    let name = match oid {
        OID_INVALID => "unknown",
        rusty_types::oid::OID_BOOL => "boolean",
        rusty_types::oid::OID_BYTEA => "bytea",
        rusty_types::oid::OID_INT2 => "smallint",
        rusty_types::oid::OID_INT4 => "integer",
        rusty_types::oid::OID_INT8 => "bigint",
        rusty_types::oid::OID_TEXT => "text",
        rusty_types::oid::OID_FLOAT4 => "real",
        rusty_types::oid::OID_FLOAT8 => "double precision",
        rusty_types::oid::OID_NUMERIC => "numeric",
        rusty_types::oid::OID_DATE => "date",
        rusty_types::oid::OID_TIME => "time",
        rusty_types::oid::OID_TIMESTAMP => "timestamp",
        rusty_types::oid::OID_TIMESTAMPTZ => "timestamptz",
        rusty_types::oid::OID_INTERVAL => "interval",
        rusty_types::oid::OID_JSON => "json",
        rusty_types::oid::OID_JSONB => "jsonb",
        _ => return format!("type {oid}"),
    };
    name.to_owned()
}

/// A human-readable name for a parsed statement.
fn statement_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::Drop(_) => "DROP",
        Statement::AlterTable(_) => "ALTER TABLE",
        Statement::Truncate(_) => "TRUNCATE",
        Statement::Transaction(_) => "transaction control",
        Statement::Set(_) => "SET",
        Statement::Show(_) => "SHOW",
        Statement::Explain(_) => "EXPLAIN",
        Statement::Copy(_) => "COPY",
        Statement::Prepare(_) => "PREPARE",
        Statement::Execute(_) => "EXECUTE",
        Statement::Deallocate(_) => "DEALLOCATE",
        Statement::Vacuum(_) => "VACUUM",
        Statement::Analyze(_) => "ANALYZE",
        Statement::Comment(_) => "COMMENT",
        Statement::Empty(_) => "empty",
    }
}
