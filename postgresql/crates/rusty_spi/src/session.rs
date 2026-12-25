//! [`SpiSession`]: the SPI implementation that runs SQL on the real engine.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusty_catalog::oid::{BOOTSTRAP_SUPERUSER, OID_ANY, OID_UNKNOWN};
use rusty_catalog::{Attribute, Catalog, IndexEntry, Oid, RelKind};
use rusty_exec::{Batch, ExecConfig, Executor};
use rusty_mvcc::{CommandId, HeapTupleHeader, Snapshot, TransactionId};
use rusty_planner::plan::{CreateTablePlan, Plan};
use rusty_planner::query::{CreateTableQuery, Query};
use rusty_plpgsql::{PlpgsqlFunction, Spi, SpiPlan, SpiResult, SpiSavepoint};
use rusty_sql::ast::{
    AlterTableAction, ColumnConstraintKind, DropObjectType, Expr, ExprKind, Statement,
};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::catalog_util::{
    catalog_without, index_by_name, next_attribute_number, resolve_type_name,
};
use crate::cursors::{
    CursorCommand, Portal, close_after_commit, is_backward, move_portal, parse_cursor, rows_size,
};
use crate::error::SpiBridgeError;
use crate::heap_store::{
    HeapProvider, HeapSink, HeapStore, backup_relation, relation_path, remove_relation_files,
    restore_relation,
};
use crate::infer::infer_param_types;
use crate::memory::{DEFAULT_PORTAL_LIMIT, PortalMemory};
use crate::state::{SavepointState, StatementState, TransactionState};

/// Key used to cache a prepared statement.
type PlanKey = (String, Vec<u32>, u64);

/// Maximum nested PL/pgSQL function invocations through the SPI.
const MAX_CALL_DEPTH: usize = 64;

/// One compiled SQL unit.
#[derive(Clone, Debug)]
enum Prepared {
    /// An empty statement.
    Empty,
    /// A planned query the executor can run.
    Query(Box<Plan>),
    /// A `CREATE TABLE` routed through the planner's utility plan.
    CreateTable(CreateTableQuery),
    /// A utility statement handled by the catalog.
    Utility {
        /// Parsed statement.
        statement: Box<Statement>,
        /// SQL text the statement came from, used to slice index expressions.
        sql: String,
    },
    /// A cursor statement.
    Cursor(CursorCommand),
    /// A call to a registered PL/pgSQL function.
    Call {
        /// Function name.
        name: String,
        /// Argument expressions, as SQL text.
        arguments: Vec<String>,
    },
}

/// One nested PL/pgSQL invocation.
#[derive(Clone, Debug)]
struct CallFrame {
    /// Function name.
    name: String,
    /// Rows produced by the invocation.
    row_count: u64,
}

/// The session programming interface over heap storage.
///
/// A session owns a catalog, the heap files of its relations, the MVCC state
/// of one transaction, open portals and a cache of prepared statements. It
/// implements [`Spi`], so a compiled PL/pgSQL function can run SQL through it.
///
/// `CREATE TABLE`, `CREATE INDEX`, `DROP`, `ALTER TABLE`, `TRUNCATE` and
/// `COMMENT` run through the session as well. Savepoints copy the heap files
/// and the in-memory catalog, so both data and catalog changes made after a
/// savepoint are rolled back together.
///
/// Cursors declared with `DECLARE ... CURSOR` are materialized into portals.
/// `WITH HOLD` portals keep their remaining rows after `COMMIT`, while other
/// portals close. `UPDATE`/`DELETE ... WHERE CURRENT OF` is rejected with
/// SQLSTATE `0A000` because the planner has no cursor-relative row identity.
/// Portal rows are accounted against a configurable memory budget
/// ([`SpiSession::set_portal_memory_limit`]).
pub struct SpiSession {
    data_dir: PathBuf,
    catalog: Catalog,
    paths: HashMap<u32, PathBuf>,
    relations: std::collections::BTreeMap<u32, rusty_heap::HeapTable>,
    txn: TransactionState,
    savepoints: Vec<SavepointState>,
    next_savepoint: u64,
    plans: HashMap<PlanKey, Vec<Prepared>>,
    portals: HashMap<String, Portal>,
    portal_memory: PortalMemory,
    functions: HashMap<String, PlpgsqlFunction>,
    call_frames: Vec<CallFrame>,
    comments: HashMap<String, String>,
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
            portals: HashMap::new(),
            portal_memory: PortalMemory::new(Some(DEFAULT_PORTAL_LIMIT)),
            functions: HashMap::new(),
            call_frames: Vec::new(),
            comments: HashMap::new(),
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

    /// Returns the names of the open portals, sorted.
    #[must_use]
    pub fn open_cursors(&self) -> Vec<String> {
        let mut names: Vec<String> = self.portals.keys().cloned().collect();
        names.sort();
        names
    }

    /// Returns an open portal by name.
    #[must_use]
    pub fn cursor(&self, name: &str) -> Option<&Portal> {
        self.portals.get(name)
    }

    /// Returns the bytes currently accounted for materialized portals.
    #[must_use]
    pub fn portal_memory_used(&self) -> usize {
        self.portal_memory.used()
    }

    /// Returns the portal memory budget, if any.
    #[must_use]
    pub fn portal_memory_limit(&self) -> Option<usize> {
        self.portal_memory.limit()
    }

    /// Replaces the portal memory budget.
    ///
    /// # Errors
    ///
    /// Returns [`SpiBridgeError::OutOfMemory`] when the open portals do not
    /// fit in `bytes`; the previous budget stays in effect.
    pub fn set_portal_memory_limit(&mut self, bytes: usize) -> Result<(), SpiBridgeError> {
        let mut memory = PortalMemory::new(Some(bytes));
        memory.rebuild(
            self.portals
                .iter()
                .map(|(name, portal)| (name.clone(), rows_size(&portal.rows))),
        )?;
        self.portal_memory = memory;
        Ok(())
    }

    /// Registers a compiled PL/pgSQL function that SQL can invoke as a scalar
    /// function.
    ///
    /// A statement of the form `SELECT name(args...)` is routed to the
    /// registered function, and its body may in turn call other registered
    /// functions.
    pub fn register_function(&mut self, name: &str, function: PlpgsqlFunction) {
        self.functions.insert(name.to_ascii_lowercase(), function);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Returns the number of nested function invocations currently active.
    #[must_use]
    pub fn call_depth(&self) -> usize {
        self.call_frames.len()
    }

    /// Returns the row count of the innermost active invocation.
    #[must_use]
    pub fn frame_row_count(&self) -> Option<u64> {
        self.call_frames.last().map(|frame| frame.row_count)
    }

    /// Returns the name of the innermost active invocation.
    #[must_use]
    pub fn active_call(&self) -> Option<&str> {
        self.call_frames.last().map(|frame| frame.name.as_str())
    }

    /// Returns the stored comment for an object.
    #[must_use]
    pub fn comment(&self, object_type: &str, name: &str) -> Option<&str> {
        self.comments
            .get(&comment_key(object_type, name))
            .map(String::as_str)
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
    /// Cursors declared without `WITH HOLD` are closed.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the commit log cannot be updated or a
    /// savepoint backup cannot be removed.
    pub fn commit(&mut self) -> Result<(), SpiBridgeError> {
        self.clear_savepoints()?;
        close_after_commit(&mut self.portals);
        self.portal_memory.rebuild(
            self.portals
                .iter()
                .map(|(name, portal)| (name.clone(), rows_size(&portal.rows))),
        )?;
        self.txn.commit()?;
        Ok(())
    }

    /// Aborts the current transaction.
    ///
    /// Rows written by the transaction stay in the heap marked aborted and
    /// become invisible to later snapshots; all cursors are closed.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the commit log cannot be updated or a
    /// savepoint backup cannot be removed.
    pub fn rollback(&mut self) -> Result<(), SpiBridgeError> {
        self.clear_savepoints()?;
        self.portals.clear();
        self.portal_memory.clear();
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
        let result = self.run_text(sql, params);
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn run_text(&mut self, sql: &str, params: &[Datum]) -> Result<SpiResult, SpiBridgeError> {
        let plan = SpiPlan::new(sql, Vec::new());
        self.execute_impl(&plan, params)
    }

    fn prepare_impl(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiBridgeError> {
        let _ = self.prepare_sql(sql, param_types)?;
        Ok(SpiPlan::new(sql, param_types.to_vec()))
    }

    /// Compiles `sql` (or returns it from the cache).
    fn prepare_sql(
        &mut self,
        sql: &str,
        param_types: &[u32],
    ) -> Result<Vec<Prepared>, SpiBridgeError> {
        let key: PlanKey = (sql.to_owned(), param_types.to_vec(), self.generation);
        if let Some(prepared) = self.plans.get(&key) {
            return Ok(prepared.clone());
        }
        let prepared = self.compile_sql(sql, param_types)?;
        self.plans.insert(key, prepared.clone());
        Ok(prepared)
    }

    fn compile_sql(&self, sql: &str, param_types: &[u32]) -> Result<Vec<Prepared>, SpiBridgeError> {
        if mentions_current_of(sql) {
            return Err(SpiBridgeError::Unsupported(
                "UPDATE/DELETE ... WHERE CURRENT OF is not supported by the planner".to_owned(),
            ));
        }
        if let Some((name, arguments)) = registered_call(sql, &self.functions) {
            return Ok(vec![Prepared::Call { name, arguments }]);
        }
        if let Some(command) = parse_cursor(sql).map_err(|message| SpiBridgeError::Sql {
            sqlstate: "42601".to_owned(),
            message,
        })? {
            return Ok(vec![Prepared::Cursor(command)]);
        }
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
            prepared.push(self.compile_statement(&statement, sql, param_types)?);
        }
        Ok(prepared)
    }

    fn compile_statement(
        &self,
        statement: &Statement,
        sql: &str,
        param_types: &[u32],
    ) -> Result<Prepared, SpiBridgeError> {
        match statement {
            Statement::Empty(_) => Ok(Prepared::Empty),
            Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => {
                let mut query: Query = rusty_planner::analyze(&self.catalog, statement)?;
                infer_param_types(&mut query, param_types);
                let plan = rusty_planner::plan_query(&query, &self.catalog)?;
                Ok(Prepared::Query(Box::new(plan)))
            }
            Statement::CreateTable(_) => {
                let query: Query = rusty_planner::analyze(&self.catalog, statement)?;
                let plan = rusty_planner::plan_query(&query, &self.catalog)?;
                match plan {
                    Plan::CreateTable(CreateTablePlan { .. }) => match query {
                        Query::CreateTable(create) => Ok(Prepared::CreateTable(create)),
                        other => Err(SpiBridgeError::Internal(format!(
                            "CREATE TABLE analyzed as {}",
                            other.command_name()
                        ))),
                    },
                    other => Err(SpiBridgeError::Internal(format!(
                        "CREATE TABLE planned as {}",
                        other.node_name()
                    ))),
                }
            }
            Statement::CreateIndex(_)
            | Statement::Drop(_)
            | Statement::AlterTable(_)
            | Statement::Truncate(_)
            | Statement::Comment(_) => Ok(Prepared::Utility {
                statement: Box::new(statement.clone()),
                sql: sql.to_owned(),
            }),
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
        let types = effective_types(&plan.param_types, params);
        if !plan.param_types.is_empty() && plan.param_types.len() != params.len() {
            return Err(SpiBridgeError::Arity {
                expected: plan.param_types.len(),
                actual: params.len(),
            });
        }
        let prepared = self.prepare_sql(&plan.sql, &types)?;
        let bound = self.bind_params(&types, params)?;
        let mut last = SpiResult::default();
        for statement in prepared {
            last = self.execute_prepared(&statement, &bound)?;
        }
        Ok(last)
    }

    fn execute_prepared(
        &mut self,
        prepared: &Prepared,
        params: &[Datum],
    ) -> Result<SpiResult, SpiBridgeError> {
        match prepared {
            Prepared::Empty => Ok(SpiResult::new(Vec::new(), "")),
            Prepared::Query(plan) => self.run_plan(plan, params),
            Prepared::CreateTable(query) => self.execute_create_table(query),
            Prepared::Utility { statement, sql } => self.execute_utility(statement, sql),
            Prepared::Cursor(command) => self.execute_cursor(command.clone(), params),
            Prepared::Call { name, arguments } => self.invoke_registered(name, arguments, params),
        }
    }

    fn bind_params(
        &self,
        param_types: &[u32],
        params: &[Datum],
    ) -> Result<Vec<Datum>, SpiBridgeError> {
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
                let columns = plan
                    .schema()
                    .iter()
                    .map(|column| column.name.clone())
                    .collect();
                let column_types = plan.schema().iter().map(|column| column.type_oid).collect();
                self.last = Some(StatementState::success(command_tag.clone(), row_count));
                Ok(SpiResult::new(rows, command_tag)
                    .with_columns(columns)
                    .with_column_types(column_types))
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
            ..ExecConfig::default()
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

    // -- DDL ---------------------------------------------------------------

    fn execute_create_table(
        &mut self,
        query: &CreateTableQuery,
    ) -> Result<SpiResult, SpiBridgeError> {
        self.txn.advance_command();
        if query.temporary {
            return Err(SpiBridgeError::Unsupported(
                "TEMPORARY tables are not supported".to_owned(),
            ));
        }
        if query.access_method != "heap" {
            return Err(SpiBridgeError::Unsupported(format!(
                "access method \"{}\"",
                query.access_method
            )));
        }
        let name = &query.relation_name;
        if self.catalog.relation_in(query.namespace, name).is_ok() {
            if query.if_not_exists {
                return Ok(SpiResult::new(Vec::new(), "CREATE TABLE"));
            }
            return Err(SpiBridgeError::Sql {
                sqlstate: "42P07".to_owned(),
                message: format!("relation \"{name}\" already exists"),
            });
        }
        let oid = self.catalog.create_relation(
            query.namespace,
            name,
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )?;
        for (index, column) in query.columns.iter().enumerate() {
            let attnum = i16::try_from(index + 1).map_err(|_| {
                SpiBridgeError::Internal(format!("relation \"{name}\" has too many columns"))
            })?;
            let mut attribute = Attribute::new(&column.name, Oid::from(column.type_oid), attnum)?;
            attribute.not_null = column.not_null;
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
        Ok(SpiResult::new(Vec::new(), "CREATE TABLE"))
    }

    fn execute_utility(
        &mut self,
        statement: &Statement,
        sql: &str,
    ) -> Result<SpiResult, SpiBridgeError> {
        self.txn.advance_command();
        match statement {
            Statement::CreateIndex(create) => self.execute_create_index(create, sql),
            Statement::Drop(drop) => self.execute_drop(drop),
            Statement::AlterTable(alter) => self.execute_alter_table(alter),
            Statement::Truncate(truncate) => self.execute_truncate(truncate),
            Statement::Comment(comment) => {
                let key = comment_key(
                    &comment.object_type,
                    &comment
                        .object
                        .parts
                        .iter()
                        .map(|part| part.value.as_str())
                        .collect::<Vec<_>>()
                        .join("."),
                );
                match &comment.comment {
                    Some(text) => {
                        self.comments.insert(key, text.clone());
                    }
                    None => {
                        self.comments.remove(&key);
                    }
                }
                Ok(SpiResult::new(Vec::new(), "COMMENT"))
            }
            other => Err(SpiBridgeError::Unsupported(format!(
                "statement is not supported by the SPI bridge: {}",
                statement_name(other)
            ))),
        }
    }

    fn execute_create_index(
        &mut self,
        create: &rusty_sql::ast::CreateIndexStmt,
        sql: &str,
    ) -> Result<SpiResult, SpiBridgeError> {
        let table_name = create
            .table
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let (relation_oid, namespace) = {
            let relation = self.catalog.relation(&table_name).map_err(|_| {
                SpiBridgeError::Planner(rusty_planner::PlannerError::undefined_table(&table_name))
            })?;
            (relation.oid, relation.namespace)
        };
        let index_name = create
            .name
            .as_ref()
            .and_then(|name| name.last())
            .map(|ident| ident.value.clone())
            .unwrap_or_else(|| format!("{table_name}_idx"));
        if let Some(existing) = index_by_name(&self.catalog, &index_name) {
            if create.if_not_exists {
                return Ok(SpiResult::new(Vec::new(), "CREATE INDEX"));
            }
            return Err(SpiBridgeError::Sql {
                sqlstate: "42P07".to_owned(),
                message: format!("relation \"{}\" already exists", existing.name),
            });
        }
        let oid = self.catalog.allocate_oid()?;
        let mut entry = IndexEntry::new(oid, &index_name, namespace, relation_oid, Oid::INVALID)?
            .with_unique(create.unique);
        for column in &create.columns {
            match &column.expr.kind {
                ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
                    let attribute = self
                        .catalog
                        .attribute(relation_oid, &reference.parts[0].value)?;
                    entry.columns.push(attribute.attnum);
                }
                _ => {
                    entry
                        .expressions
                        .push(column.expr.span.text(sql).to_owned());
                    entry.columns.push(0);
                }
            }
        }
        if let Some(predicate) = &create.where_clause {
            entry.predicate = Some(predicate.span.text(sql).to_owned());
        }
        self.catalog.add_index(entry)?;
        self.generation = self.generation.wrapping_add(1);
        Ok(SpiResult::new(Vec::new(), "CREATE INDEX"))
    }

    fn execute_drop(
        &mut self,
        drop: &rusty_sql::ast::DropStmt,
    ) -> Result<SpiResult, SpiBridgeError> {
        let mut dropped_relations = HashSet::new();
        let mut dropped_indexes = HashSet::new();
        for name in &drop.names {
            let object = name
                .last()
                .map(|ident| ident.value.clone())
                .unwrap_or_default();
            match drop.object_type {
                DropObjectType::Table => match self.catalog.relation(&object) {
                    Ok(relation) => {
                        dropped_relations.insert(relation.oid);
                    }
                    Err(_) if drop.if_exists => continue,
                    Err(_) => {
                        return Err(SpiBridgeError::Planner(
                            rusty_planner::PlannerError::undefined_table(&object),
                        ));
                    }
                },
                DropObjectType::Index => match index_by_name(&self.catalog, &object) {
                    Some(index) => {
                        dropped_indexes.insert(index.oid);
                    }
                    None if drop.if_exists => continue,
                    None => {
                        return Err(SpiBridgeError::Sql {
                            sqlstate: "42704".to_owned(),
                            message: format!("index \"{object}\" does not exist"),
                        });
                    }
                },
                other => {
                    return Err(SpiBridgeError::Unsupported(format!(
                        "DROP {}",
                        drop_object_name(other)
                    )));
                }
            }
        }
        if !dropped_relations.is_empty() || !dropped_indexes.is_empty() {
            let rebuilt = catalog_without(&self.catalog, &dropped_relations, &dropped_indexes)?;
            self.catalog = rebuilt;
            for oid in &dropped_relations {
                self.relations.remove(&oid.value());
                if let Some(path) = self.paths.remove(&oid.value()) {
                    remove_relation_files(&path)?;
                }
            }
            self.portals.retain(|_, portal| {
                let mut oids = BTreeSet::new();
                collect_relation_oids(&portal.plan, &mut oids);
                oids.is_disjoint(
                    &dropped_relations
                        .iter()
                        .map(|oid| oid.value())
                        .collect::<BTreeSet<_>>(),
                )
            });
            self.generation = self.generation.wrapping_add(1);
        }
        let tag = match drop.object_type {
            DropObjectType::Table => "DROP TABLE",
            DropObjectType::Index => "DROP INDEX",
            other => drop_object_name(other),
        };
        Ok(SpiResult::new(Vec::new(), tag))
    }

    fn execute_alter_table(
        &mut self,
        alter: &rusty_sql::ast::AlterTableStmt,
    ) -> Result<SpiResult, SpiBridgeError> {
        let table_name = alter
            .table
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let relation = match self.catalog.relation(&table_name) {
            Ok(relation) => relation.oid,
            Err(_) if alter.if_exists => return Ok(SpiResult::new(Vec::new(), "ALTER TABLE")),
            Err(_) => {
                return Err(SpiBridgeError::Planner(
                    rusty_planner::PlannerError::undefined_table(&table_name),
                ));
            }
        };
        for action in &alter.actions {
            match action {
                AlterTableAction::AddColumn {
                    if_not_exists,
                    column,
                } => {
                    if self.catalog.attribute(relation, &column.name.value).is_ok() {
                        if *if_not_exists {
                            continue;
                        }
                        return Err(SpiBridgeError::Sql {
                            sqlstate: "42701".to_owned(),
                            message: format!(
                                "column \"{}\" of relation \"{table_name}\" already exists",
                                column.name.value
                            ),
                        });
                    }
                    let type_oid = resolve_type_name(&column.type_name)?;
                    let attnum = next_attribute_number(&self.catalog, relation)?;
                    let mut attribute =
                        Attribute::new(&column.name.value, Oid::from(type_oid), attnum)?;
                    attribute.not_null = column.constraints.iter().any(|constraint| {
                        matches!(
                            constraint.kind,
                            ColumnConstraintKind::NotNull | ColumnConstraintKind::PrimaryKey
                        )
                    });
                    self.catalog.add_attribute(relation, attribute)?;
                    self.rewrite_relation(relation, |mut row| {
                        row.push(Datum::Null);
                        row
                    })?;
                }
                AlterTableAction::DropColumn { if_exists, name } => {
                    let attribute = match self.catalog.attribute(relation, &name.value) {
                        Ok(attribute) => attribute.clone(),
                        Err(_) if *if_exists => continue,
                        Err(_) => {
                            return Err(SpiBridgeError::Sql {
                                sqlstate: "42703".to_owned(),
                                message: format!(
                                    "column \"{}\" of relation \"{table_name}\" does not exist",
                                    name.value
                                ),
                            });
                        }
                    };
                    let position = self
                        .catalog
                        .relation_by_oid(relation)?
                        .visible_attributes()
                        .position(|column| column.attnum == attribute.attnum)
                        .unwrap_or(0);
                    self.catalog.drop_attribute(relation, attribute.attnum)?;
                    self.rewrite_relation(relation, |mut row| {
                        if position < row.len() {
                            row.remove(position);
                        }
                        row
                    })?;
                }
                AlterTableAction::SetDefault { column, value } => {
                    let attribute = self.catalog.attribute(relation, &column.value).map_err(|_| {
                        SpiBridgeError::Sql {
                            sqlstate: "42703".to_owned(),
                            message: format!(
                                "column \"{}\" of relation \"{table_name}\" does not exist",
                                column.value
                            ),
                        }
                    })?;
                    let attnum = attribute.attnum;
                    let expression = rusty_sql::deparse_expr(value);
                    self.catalog
                        .set_attribute_default(relation, attnum, Some(expression))?;
                }
                AlterTableAction::DropDefault { column } => {
                    let attribute = self.catalog.attribute(relation, &column.value).map_err(|_| {
                        SpiBridgeError::Sql {
                            sqlstate: "42703".to_owned(),
                            message: format!(
                                "column \"{}\" of relation \"{table_name}\" does not exist",
                                column.value
                            ),
                        }
                    })?;
                    self.catalog
                        .set_attribute_default(relation, attribute.attnum, None)?;
                }
                AlterTableAction::RenameTable(_) | AlterTableAction::RenameColumn { .. } => {
                    return Err(SpiBridgeError::Unsupported(
                        "ALTER TABLE RENAME is not supported".to_owned(),
                    ));
                }
                other => {
                    return Err(SpiBridgeError::Unsupported(format!(
                        "ALTER TABLE action {other:?}"
                    )));
                }
            }
        }
        self.generation = self.generation.wrapping_add(1);
        Ok(SpiResult::new(Vec::new(), "ALTER TABLE"))
    }

    fn execute_truncate(
        &mut self,
        truncate: &rusty_sql::ast::TruncateStmt,
    ) -> Result<SpiResult, SpiBridgeError> {
        for name in &truncate.tables {
            let table_name = name
                .last()
                .map(|ident| ident.value.clone())
                .unwrap_or_default();
            let relation = self.catalog.relation(&table_name).map_err(|_| {
                SpiBridgeError::Planner(rusty_planner::PlannerError::undefined_table(&table_name))
            })?;
            let oid = relation.oid;
            let path = self.paths.get(&oid.value()).cloned().ok_or_else(|| {
                SpiBridgeError::Internal(format!("no heap storage for relation {oid}"))
            })?;
            self.relations.remove(&oid.value());
            let table = rusty_heap::HeapTable::create(&path)?;
            self.relations.insert(oid.value(), table);
            self.portals
                .retain(|_, portal| !plan_references(&portal.plan, oid));
        }
        Ok(SpiResult::new(Vec::new(), "TRUNCATE TABLE"))
    }

    /// Rewrites a relation's visible rows with `transform`.
    fn rewrite_relation(
        &mut self,
        oid: Oid,
        mut transform: impl FnMut(Vec<Datum>) -> Vec<Datum>,
    ) -> Result<(), SpiBridgeError> {
        let path = self.paths.get(&oid.value()).cloned().ok_or_else(|| {
            SpiBridgeError::Internal(format!("no heap storage for relation {oid}"))
        })?;
        let xid = self.txn.xid.unwrap_or(TransactionId::INVALID);
        let snapshot = self.txn.snapshot.clone();
        let rows: Vec<Vec<Datum>> = {
            let table = HeapStore::relation(&mut self.relations, &self.paths, oid)?;
            table
                .scan(&snapshot, &self.txn.clog, xid)?
                .into_iter()
                .map(|tuple| tuple.values)
                .collect()
        };
        let rows: Vec<Vec<Datum>> = rows.into_iter().map(&mut transform).collect();
        let xid = self.txn.ensure_xid()?;
        let command_id = self.txn.command_id;
        self.relations.remove(&oid.value());
        let table = rusty_heap::HeapTable::create(&path)?;
        for row in rows {
            table.insert(HeapTupleHeader::new(xid, command_id), &row)?;
        }
        self.relations.insert(oid.value(), table);
        Ok(())
    }

    // -- Cursors -----------------------------------------------------------

    fn execute_cursor(
        &mut self,
        command: CursorCommand,
        params: &[Datum],
    ) -> Result<SpiResult, SpiBridgeError> {
        match command {
            CursorCommand::Declare {
                name,
                with_hold,
                scroll,
                query,
            } => {
                if self.portals.contains_key(&name) {
                    return Err(SpiBridgeError::Sql {
                        sqlstate: "42P03".to_owned(),
                        message: format!("cursor \"{name}\" already exists"),
                    });
                }
                let (plan, result) = self.run_cursor_query(&query, params)?;
                self.portal_memory.reserve(&name, rows_size(&result.rows))?;
                self.portals.insert(
                    name.clone(),
                    Portal {
                        name,
                        plan,
                        rows: result.rows,
                        position: 0,
                        with_hold,
                        scroll,
                    },
                );
                Ok(SpiResult::new(Vec::new(), "DECLARE CURSOR"))
            }
            CursorCommand::Fetch {
                name,
                direction,
                move_only,
            } => {
                let portal = self
                    .portals
                    .get_mut(&name)
                    .ok_or_else(|| SpiBridgeError::Sql {
                        sqlstate: "34000".to_owned(),
                        message: format!("cursor \"{name}\" does not exist"),
                    })?;
                if !portal.scroll && is_backward(direction) {
                    return Err(SpiBridgeError::Sql {
                        sqlstate: "55000".to_owned(),
                        message: format!("cursor \"{name}\" can only scan forward"),
                    });
                }
                let rows =
                    move_portal(portal, direction).map_err(|message| SpiBridgeError::Sql {
                        sqlstate: "42601".to_owned(),
                        message,
                    })?;
                let count = rows.len();
                if move_only {
                    Ok(SpiResult::new(Vec::new(), format!("MOVE {count}")))
                } else {
                    Ok(SpiResult::new(rows, format!("FETCH {count}")))
                }
            }
            CursorCommand::Close { name } => match name {
                Some(name) => {
                    if self.portals.remove(&name).is_none() {
                        return Err(SpiBridgeError::Sql {
                            sqlstate: "34000".to_owned(),
                            message: format!("cursor \"{name}\" does not exist"),
                        });
                    }
                    self.portal_memory.release(&name);
                    Ok(SpiResult::new(Vec::new(), "CLOSE CURSOR"))
                }
                None => {
                    self.portals.clear();
                    self.portal_memory.clear();
                    Ok(SpiResult::new(Vec::new(), "CLOSE CURSOR"))
                }
            },
        }
    }

    fn run_cursor_query(
        &mut self,
        query: &str,
        params: &[Datum],
    ) -> Result<(Plan, SpiResult), SpiBridgeError> {
        let types = effective_types(&[], params);
        let prepared = self.prepare_sql(query, &types)?;
        let mut plan = None;
        let mut result = SpiResult::default();
        for statement in prepared {
            match statement {
                Prepared::Query(planned) => {
                    result = self.run_plan(&planned, params)?;
                    plan = Some(*planned);
                }
                Prepared::Empty => {}
                _ => {
                    return Err(SpiBridgeError::Unsupported(
                        "a cursor must be declared over a query".to_owned(),
                    ));
                }
            }
        }
        let plan = plan.ok_or_else(|| SpiBridgeError::Parse {
            message: "cursor query is empty".to_owned(),
            position: 0,
        })?;
        Ok((plan, result))
    }

    // -- Nested SPI --------------------------------------------------------

    fn invoke_registered(
        &mut self,
        name: &str,
        arguments: &[String],
        params: &[Datum],
    ) -> Result<SpiResult, SpiBridgeError> {
        if self.call_frames.len() >= MAX_CALL_DEPTH {
            return Err(SpiBridgeError::Sql {
                sqlstate: "54001".to_owned(),
                message: format!(
                    "stack depth limit exceeded (maximum {MAX_CALL_DEPTH} nested SPI calls)"
                ),
            });
        }
        let savepoint = self.savepoint_impl()?;
        self.call_frames.push(CallFrame {
            name: name.to_owned(),
            row_count: 0,
        });
        let outcome = self.invoke_registered_inner(name, arguments, params);
        match outcome {
            Ok(result) => {
                self.release_impl(savepoint)?;
                self.call_frames.pop();
                Ok(result)
            }
            Err(error) => {
                let _ = self.rollback_to_impl(savepoint);
                let _ = self.release_impl(savepoint);
                self.call_frames.pop();
                Err(error)
            }
        }
    }

    fn invoke_registered_inner(
        &mut self,
        name: &str,
        arguments: &[String],
        params: &[Datum],
    ) -> Result<SpiResult, SpiBridgeError> {
        let args = if arguments.is_empty() {
            Vec::new()
        } else {
            let query = format!("SELECT {}", arguments.join(", "));
            let types = effective_types(&[], params);
            let plan = SpiPlan::new(&query, types);
            let result = self.execute_impl(&plan, params)?;
            result.rows.into_iter().next().unwrap_or_default()
        };
        let mut function = self
            .functions
            .remove(name)
            .ok_or_else(|| SpiBridgeError::Internal(format!("function \"{name}\" vanished")))?;
        let call = function.call(&args, self);
        self.functions.insert(name.to_owned(), function);
        let call = call.map_err(SpiBridgeError::from)?;
        let rows = if call.rows.is_empty() {
            vec![vec![call.value]]
        } else {
            call.rows
        };
        let count = rows.len() as u64;
        let tag = format!("SELECT {count}");
        self.last = Some(StatementState::success(tag.clone(), count));
        if let Some(frame) = self.call_frames.last_mut() {
            frame.row_count = count;
        }
        Ok(SpiResult::new(rows, tag))
    }

    // -- Savepoints --------------------------------------------------------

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
            catalog: self.catalog.clone(),
            paths: self.paths.clone(),
            portals: self.portals.clone(),
        });
        Ok(SpiSavepoint(id))
    }

    fn rollback_to_impl(&mut self, savepoint: SpiSavepoint) -> Result<(), SpiBridgeError> {
        let index = usize::try_from(savepoint.0).unwrap_or(0);
        if index == 0 || index > self.savepoints.len() {
            return Ok(());
        }
        let target = self.savepoints[index - 1].clone();
        self.relations.clear();
        let extra: Vec<PathBuf> = self
            .paths
            .iter()
            .filter(|(oid, _)| !target.paths.contains_key(oid))
            .map(|(_, path)| path.clone())
            .collect();
        for path in extra {
            remove_relation_files(&path)?;
        }
        self.catalog = target.catalog;
        self.paths = target.paths;
        self.portals = target.portals;
        self.portal_memory.rebuild(
            self.portals
                .iter()
                .map(|(name, portal)| (name.clone(), rows_size(&portal.rows))),
        )?;
        for (oid, path) in &self.paths {
            restore_relation(path, Oid::new(*oid), &target.backup)?;
        }
        while self.savepoints.len() > index {
            let removed = self
                .savepoints
                .pop()
                .ok_or_else(|| SpiBridgeError::Internal("savepoint stack underflow".to_owned()))?;
            remove_dir(&removed.backup)?;
        }
        self.txn.command_id = target.command_id;
        self.txn.snapshot = target.snapshot;
        self.generation = self.generation.wrapping_add(1);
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
        match self.run_text(sql, params) {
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

/// Returns the parameter types to compile with: the declared ones, or the
/// types of the supplied datums for dynamic SQL.
fn effective_types(declared: &[u32], params: &[Datum]) -> Vec<u32> {
    if declared.is_empty() {
        params.iter().map(Datum::type_oid).collect()
    } else {
        declared.to_vec()
    }
}

/// Returns the key used for stored comments.
fn comment_key(object_type: &str, name: &str) -> String {
    format!("{} {}", object_type.to_ascii_uppercase(), name)
}

/// Recognizes `SELECT name(args...)` when `name` is a registered function.
fn registered_call(
    sql: &str,
    functions: &HashMap<String, PlpgsqlFunction>,
) -> Option<(String, Vec<String>)> {
    let statements = rusty_sql::parse_sql(sql).ok()?;
    let [Statement::Select(select)] = statements.as_slice() else {
        return None;
    };
    if !select.order_by.is_empty() || select.limit.is_some() || select.offset.is_some() {
        return None;
    }
    let rusty_sql::ast::SelectBody::Simple(simple) = &select.body else {
        return None;
    };
    if !simple.from.is_empty() || simple.selection.is_some() || simple.targets.len() != 1 {
        return None;
    }
    let rusty_sql::ast::SelectItemKind::Expr(Expr {
        kind: ExprKind::Function(call),
        ..
    }) = &simple.targets[0].kind
    else {
        return None;
    };
    if call.star || call.distinct || call.filter.is_some() || call.over.is_some() {
        return None;
    }
    let name = call
        .name
        .last()
        .map(|ident| ident.value.to_ascii_lowercase())?;
    if !functions.contains_key(&name) {
        return None;
    }
    let mut arguments = Vec::with_capacity(call.args.len());
    for argument in &call.args {
        match argument {
            rusty_sql::ast::FunctionArg::Expr(expression) => {
                arguments.push(expression.span.text(sql).to_owned());
            }
        }
    }
    Some((name, arguments))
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

/// Returns `true` when `plan` reads `oid`.
fn plan_references(plan: &Plan, oid: Oid) -> bool {
    let mut oids = BTreeSet::new();
    collect_relation_oids(plan, &mut oids);
    oids.contains(&oid.value())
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

/// Returns the SQL name of a DROP object kind.
fn drop_object_name(object: DropObjectType) -> &'static str {
    match object {
        DropObjectType::Table => "TABLE",
        DropObjectType::Index => "INDEX",
        DropObjectType::View => "VIEW",
        DropObjectType::Sequence => "SEQUENCE",
        DropObjectType::Schema => "SCHEMA",
        DropObjectType::Database => "DATABASE",
        DropObjectType::Type => "TYPE",
        DropObjectType::Function => "FUNCTION",
        _ => "OBJECT",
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
        rusty_types::oid::OID_TIMETZ => "timetz",
        rusty_types::oid::OID_TIMESTAMP => "timestamp",
        rusty_types::oid::OID_TIMESTAMPTZ => "timestamptz",
        rusty_types::oid::OID_INTERVAL => "interval",
        rusty_types::oid::OID_JSON => "json",
        rusty_types::oid::OID_JSONB => "jsonb",
        _ => return format!("type {oid}"),
    };
    name.to_owned()
}

/// Returns `true` when `sql` contains the keywords `CURRENT OF` outside
/// strings, identifiers and comments.
fn mentions_current_of(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut words: Vec<String> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\'' {
                        if bytes.get(index + 1) == Some(&b'\'') {
                            index += 2;
                            continue;
                        }
                        index += 1;
                        break;
                    }
                    index += 1;
                }
            }
            b'"' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'"' {
                        if bytes.get(index + 1) == Some(&b'"') {
                            index += 2;
                            continue;
                        }
                        index += 1;
                        break;
                    }
                    index += 1;
                }
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            byte if byte.is_ascii_alphanumeric() || byte == b'_' => {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                words.push(sql[start..index].to_ascii_uppercase());
            }
            _ => index += 1,
        }
    }
    words
        .windows(2)
        .any(|pair| pair[0] == "CURRENT" && pair[1] == "OF")
}

/// A human-readable name for a parsed statement.
fn statement_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE",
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
        _ => "utility",
    }
}
