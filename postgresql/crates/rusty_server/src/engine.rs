//! Engine-backed storage, catalog and query execution.
//!
//! A server started with `-D <PGDATA>` opens a real data directory: it reads
//! the catalog snapshot written by `initdb`, bootstraps the in-memory catalog,
//! opens the commit log, the WAL and a shared buffer pool, and keeps one heap
//! or columnar relation per user table. Sessions share this state through a
//! worker thread and a channel, so a statement from one session sees exactly
//! the committed rows and the in-progress transactions of the others.
//!
//! ## Transactions
//!
//! `rusty_mvcc::TransactionManager` keeps a single stack of active
//! transactions, which fits one backend but not many concurrent sessions. The
//! server therefore owns the shared transaction table the MVCC crate describes
//! as its threading plan: a next-xid counter, the set of in-progress ids and
//! the [`Clog`] that records outcomes. Snapshots and tuple visibility are still
//! [`rusty_mvcc`]'s. `READ COMMITTED` takes a snapshot per statement,
//! `REPEATABLE READ` keeps the first one for the whole transaction, and
//! commit/abort update the commit log.
//!
//! ## Storage
//!
//! A heap relation is stored under `PGDATA/base/<relation oid>`; a columnar
//! relation uses the directory `PGDATA/base/<relation oid>_columnar`. Without
//! a data directory the server keeps its original in-memory demo mode:
//! constant expressions, `SHOW` and `SET` work, table storage reports
//! [`crate::error::DbError::feature_not_supported`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, SyncSender, sync_channel};
use std::thread;

use rusty_catalog::{
    Attribute, BOOTSTRAP_SUPERUSER, Catalog, CatalogError, DatabaseEntry, Namespace, Oid, RelKind,
    Relation, RelationOptions, RoleEntry,
};
use rusty_columnar::{
    ColumnarTable, MvccScan, RowId, ScanRequest, TableOptions as ColumnarOptions,
};
use rusty_exec::{Batch, ExecConfig, ExecError, Executor, TableCursor, TableProvider, TableSink};
use rusty_funcs::cast;
use rusty_heap::{HeapTable, Tid};
use rusty_initdb::{CatalogSnapshot, read_snapshot, write_snapshot};
use rusty_mvcc::{Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus};
use rusty_planner::plan::{Plan, PlanColumn};
use rusty_planner::{PlannerError, analyze, explain, plan_query};
use rusty_sql::ast::{ColumnConstraintKind, CopyStmt, CreateTableStmt, ObjectName, Statement};
use rusty_storage::BufferPool;
use rusty_types::Datum;
use rusty_types::oid;
use rusty_wal::{WalConfig, WalWriter};

use crate::dispatch::{QueryResult, field_description};
use crate::error::{DbError, sqlstate};

/// Catalog metadata file for user relations, stored in `global/`.
const RELATIONS_FILE: &str = "relations.catalog";
/// File holding the next transaction id, stored in `global/`.
const NEXT_XID_FILE: &str = "next_xid";
/// Magic that starts the relation metadata file.
const RELATIONS_MAGIC: &[u8; 8] = b"RUSTYREL";
/// Version of the relation metadata layout.
const RELATIONS_VERSION: u32 = 1;

/// Per-session transaction state.
#[derive(Clone, Debug, Default)]
pub(crate) struct TxnContext {
    /// Whether a transaction is open (explicit or implicit).
    pub open: bool,
    /// Whether the client wrote `BEGIN`.
    pub explicit: bool,
    /// The transaction id, assigned on the first write.
    pub xid: Option<TransactionId>,
    /// Snapshot kept for `REPEATABLE READ`.
    pub snapshot: Option<Snapshot>,
    /// Whether the isolation level is `REPEATABLE READ` (or stricter).
    pub repeatable_read: bool,
    /// Current command id within the transaction.
    pub command_id: u32,
}

impl TxnContext {
    /// Starts a transaction context.
    pub(crate) fn begin(&mut self, explicit: bool, repeatable_read: bool) {
        if self.open {
            return;
        }
        self.open = true;
        self.explicit = explicit;
        self.xid = None;
        self.snapshot = None;
        self.repeatable_read = repeatable_read;
        self.command_id = 0;
    }

    /// Clears the transaction context.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// The shared engine of one server.
///
/// The engine state is owned by a dedicated thread because the commit log's
/// sync hook is not `Send`. Sessions talk to that thread through a channel and
/// one request is processed at a time, which gives the same serialization a
/// mutex would without moving non-`Send` state between threads.
pub(crate) struct Engine {
    requests: Mutex<Sender<Request>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

/// Result of a `COPY ... TO STDOUT` request: encoded data and row count.
type CopyToReply = SyncSender<(TxnContext, Result<(Vec<u8>, u64), DbError>)>;

/// One column of a COPY operation: heap position, type OID and name.
type CopyColumn = (usize, u32, String);

/// Resolved COPY target: relation OID, selected columns and heap width.
type CopyShape = (Oid, Vec<CopyColumn>, usize);

/// One request handled by the engine thread.
enum Request {
    Open {
        data_dir: PathBuf,
        reply: SyncSender<Result<(), DbError>>,
    },
    Commit {
        context: TxnContext,
        failed: bool,
        reply: SyncSender<(TxnContext, Result<String, DbError>)>,
    },
    Rollback {
        context: TxnContext,
        reply: SyncSender<(TxnContext, Result<(), DbError>)>,
    },
    Describe {
        statement: Statement,
        reply: SyncSender<Result<Option<Vec<rusty_pgwire::FieldDescription>>, DbError>>,
    },
    CopyColumns {
        statement: CopyStmt,
        reply: SyncSender<Result<usize, DbError>>,
    },
    CopyFrom {
        context: TxnContext,
        statement: CopyStmt,
        data: Vec<u8>,
        reply: SyncSender<(TxnContext, Result<u64, DbError>)>,
    },
    CopyTo {
        context: TxnContext,
        statement: CopyStmt,
        reply: CopyToReply,
    },
    Execute {
        context: TxnContext,
        statement: Statement,
        batch_size: usize,
        access_method: String,
        reply: SyncSender<(TxnContext, Result<QueryResult, DbError>)>,
    },
}

struct EngineInner {
    data_dir: PathBuf,
    catalog: Catalog,
    relations: BTreeMap<u32, TableStorage>,
    clog: Clog,
    next_xid: TransactionId,
    active: BTreeSet<u32>,
    next_xid_path: PathBuf,
    relations_path: PathBuf,
    _wal: Option<WalWriter>,
    _buffers: BufferPool,
}

impl Engine {
    /// Opens a data directory, loading its catalog snapshot and relation
    /// metadata.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the snapshot, catalog metadata, commit log or
    /// WAL cannot be read or created.
    fn open_inner(data_dir: PathBuf) -> Result<EngineInner, DbError> {
        for directory in ["base", "global", "pg_wal", "pg_xact"] {
            let path = data_dir.join(directory);
            fs::create_dir_all(&path).map_err(|error| io_error(&path, &error))?;
        }

        let mut catalog = Catalog::bootstrap().map_err(catalog_error)?;
        let snapshot_path = data_dir.join("global").join("catalog.snapshot");
        if snapshot_path.exists() {
            let snapshot = read_snapshot(&snapshot_path).map_err(|error| {
                DbError::new(
                    sqlstate::CONNECTION_EXCEPTION,
                    format!(
                        "could not read catalog snapshot {}: {error}",
                        snapshot_path.display()
                    ),
                )
            })?;
            apply_snapshot(&mut catalog, &snapshot)?;
        } else {
            let snapshot = CatalogSnapshot::from_catalog(&catalog, 0, Vec::new());
            write_snapshot(&snapshot_path, &snapshot).map_err(|error| {
                DbError::new(
                    sqlstate::CONNECTION_EXCEPTION,
                    format!(
                        "could not write catalog snapshot {}: {error}",
                        snapshot_path.display()
                    ),
                )
            })?;
        }

        let relations_path = data_dir.join("global").join(RELATIONS_FILE);
        let stored = read_relations_file(&relations_path)?;
        let mut relations = BTreeMap::new();
        for relation in stored {
            let oid = relation.oid.value();
            if catalog.relation_by_oid(relation.oid).is_err() {
                catalog
                    .add_relation(relation.clone())
                    .map_err(catalog_error)?;
            }
            for attribute in &relation.columns {
                if catalog
                    .attribute_by_number(relation.oid, attribute.attnum)
                    .is_err()
                {
                    catalog
                        .add_attribute(relation.oid, attribute.clone())
                        .map_err(catalog_error)?;
                }
            }
            let method = AccessMethod::from_name(&relation.options.access_method);
            let storage = match method {
                AccessMethod::Heap => {
                    let path = relation_path(&data_dir, oid);
                    let table = if path.exists() {
                        HeapTable::open(&path).map_err(heap_error)?
                    } else {
                        HeapTable::create(&path).map_err(heap_error)?
                    };
                    TableStorage::Heap(Box::new(table))
                }
                AccessMethod::Columnar => {
                    let path = columnar_path(&data_dir, oid);
                    let columns = relation.visible_attributes().count();
                    let table = if path.exists() {
                        ColumnarTable::open(&path).map_err(columnar_error)?
                    } else {
                        ColumnarTable::create(&path, columns, ColumnarOptions::default())
                            .map_err(columnar_error)?
                    };
                    TableStorage::Columnar(Box::new(table))
                }
            };
            relations.insert(oid, storage);
        }

        let clog = Clog::open(data_dir.join("pg_xact")).map_err(mvcc_error)?;
        let next_xid_path = data_dir.join("global").join(NEXT_XID_FILE);
        let next_xid = read_next_xid(&next_xid_path)?;
        let wal = WalWriter::create(data_dir.join("pg_wal"), WalConfig::default()).ok();
        let buffers = BufferPool::new(128);

        Ok(EngineInner {
            data_dir,
            catalog,
            relations,
            clog,
            next_xid,
            active: BTreeSet::new(),
            next_xid_path,
            relations_path,
            _wal: wal,
            _buffers: buffers,
        })
    }

    /// Opens a data directory in a dedicated engine thread.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the data directory cannot be opened.
    pub(crate) fn open(data_dir: PathBuf) -> Result<Self, DbError> {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        thread::spawn(move || engine_loop(request_rx));
        let engine = Self {
            requests: Mutex::new(request_tx),
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        engine.send(Request::Open {
            data_dir,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())??;
        Ok(engine)
    }

    fn send(&self, request: Request) -> Result<(), DbError> {
        let sender = self.requests.lock().map_err(|_| {
            DbError::new(
                sqlstate::INTERNAL_ERROR,
                "the database engine channel lock was poisoned",
            )
        })?;
        sender.send(request).map_err(|_| engine_gone())
    }

    /// Starts an explicit transaction.
    pub(crate) fn begin(&self, context: &mut TxnContext, repeatable_read: bool) {
        context.begin(true, repeatable_read);
    }

    /// Commits the session's transaction, returning the command tag.
    ///
    /// A transaction marked failed is aborted instead, and the tag is
    /// `ROLLBACK` like PostgreSQL reports for `COMMIT` in an aborted block.
    pub(crate) fn commit(&self, context: &mut TxnContext, failed: bool) -> Result<String, DbError> {
        if !context.open {
            context.clear();
            return Ok("COMMIT".to_owned());
        }
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Commit {
            context: context.clone(),
            failed,
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }

    /// Rolls the session's transaction back.
    pub(crate) fn rollback(&self, context: &mut TxnContext) -> Result<(), DbError> {
        if !context.open {
            context.clear();
            return Ok(());
        }
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Rollback {
            context: context.clone(),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }

    /// Returns the number of columns a `COPY` statement moves.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the relation or a named column does not exist.
    pub(crate) fn copy_columns(&self, statement: &CopyStmt) -> Result<usize, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::CopyColumns {
            statement: statement.clone(),
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())?
    }

    /// Inserts `COPY ... FROM STDIN` data.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] for malformed input, an unknown relation or a
    /// storage failure.
    pub(crate) fn copy_from(
        &self,
        context: &mut TxnContext,
        statement: &CopyStmt,
        data: &[u8],
    ) -> Result<u64, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::CopyFrom {
            context: context.clone(),
            statement: statement.clone(),
            data: data.to_vec(),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }

    /// Formats `COPY ... TO STDOUT` data.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] for an unknown relation, an unsupported option or
    /// a storage failure.
    pub(crate) fn copy_to(
        &self,
        context: &mut TxnContext,
        statement: &CopyStmt,
    ) -> Result<(Vec<u8>, u64), DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::CopyTo {
            context: context.clone(),
            statement: statement.clone(),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }

    /// Returns the row shape of a statement for the extended protocol's
    /// `Describe` message.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when analysis or planning fails.
    pub(crate) fn describe(
        &self,
        statement: &Statement,
    ) -> Result<Option<Vec<rusty_pgwire::FieldDescription>>, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Describe {
            statement: statement.clone(),
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())?
    }

    /// Executes one statement that needs the engine.
    ///
    /// The statement runs inside an implicit transaction unless the session
    /// already opened one. On failure an implicit transaction is aborted; an
    /// explicit one stays open until the client rolls back.
    pub(crate) fn execute(
        &self,
        context: &mut TxnContext,
        statement: &Statement,
        batch_size: usize,
        access_method: &str,
    ) -> Result<QueryResult, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Execute {
            context: context.clone(),
            statement: statement.clone(),
            batch_size,
            access_method: access_method.to_owned(),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }
}

/// Runs the engine thread: it owns the non-`Send` commit log and answers one
/// request at a time.
fn engine_loop(requests: Receiver<Request>) {
    let mut inner: Option<EngineInner> = None;
    while let Ok(request) = requests.recv() {
        match request {
            Request::Open { data_dir, reply } => {
                let result = match Engine::open_inner(data_dir) {
                    Ok(opened) => {
                        inner = Some(opened);
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
            }
            Request::Commit {
                context,
                failed,
                reply,
            } => {
                let (mut context, result) = match inner.as_mut() {
                    Some(inner) => {
                        let result = if failed {
                            inner.abort(&context).map(|()| "ROLLBACK".to_owned())
                        } else {
                            inner.commit(&context).map(|()| "COMMIT".to_owned())
                        };
                        (context, result)
                    }
                    None => (context, Err(engine_gone())),
                };
                context.clear();
                let _ = reply.send((context, result));
            }
            Request::Rollback { context, reply } => {
                let (mut context, result) = match inner.as_mut() {
                    Some(inner) => {
                        let result = inner.abort(&context);
                        (context, result)
                    }
                    None => (context, Err(engine_gone())),
                };
                context.clear();
                let _ = reply.send((context, result));
            }
            Request::Describe { statement, reply } => {
                let result = match inner.as_ref() {
                    Some(inner) => describe_statement(inner, &statement),
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
            }
            Request::CopyColumns { statement, reply } => {
                let result = match inner.as_ref() {
                    Some(inner) => inner.copy_columns(&statement),
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
            }
            Request::CopyFrom {
                context,
                statement,
                data,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => inner.copy_from_context(context, &statement, &data),
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
            Request::CopyTo {
                context,
                statement,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => inner.copy_to_context(context, &statement),
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
            Request::Execute {
                context,
                statement,
                batch_size,
                access_method,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => {
                        inner.run_context(context, statement, batch_size, &access_method)
                    }
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
        }
    }
}

fn engine_gone() -> DbError {
    DbError::new(
        sqlstate::CONNECTION_EXCEPTION,
        "the database engine is no longer running",
    )
}

fn describe_statement(
    inner: &EngineInner,
    statement: &Statement,
) -> Result<Option<Vec<rusty_pgwire::FieldDescription>>, DbError> {
    match statement {
        Statement::CreateTable(_) => Ok(None),
        Statement::Explain(_) => Ok(Some(vec![field_description("QUERY PLAN", oid::OID_TEXT)])),
        Statement::Select(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_) => {
            let query = analyze(&inner.catalog, statement).map_err(planner_error)?;
            let plan = plan_query(&query, &inner.catalog).map_err(planner_error)?;
            let columns = match &plan {
                Plan::Insert(node) => &node.returning,
                Plan::Update(node) => &node.returning,
                Plan::Delete(node) => &node.returning,
                _ => {
                    return Ok(Some(
                        plan.schema()
                            .iter()
                            .map(|column| field_description(column.name.clone(), column.type_oid))
                            .collect(),
                    ));
                }
            };
            if columns.is_empty() {
                Ok(None)
            } else {
                Ok(Some(
                    columns
                        .iter()
                        .map(|entry| field_description(entry.name.clone(), entry.type_oid()))
                        .collect(),
                ))
            }
        }
        _ => Ok(None),
    }
}

/// The table access methods the server knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccessMethod {
    Heap,
    Columnar,
}

impl AccessMethod {
    fn from_name(name: &str) -> Self {
        match name {
            "rustycolumnar" | "columnar" => Self::Columnar,
            _ => Self::Heap,
        }
    }

    fn catalog_options(self) -> RelationOptions {
        match self {
            Self::Heap => RelationOptions::heap(),
            Self::Columnar => RelationOptions::columnar(),
        }
    }
}

/// The storage of one relation.
#[derive(Debug)]
enum TableStorage {
    Heap(Box<HeapTable>),
    Columnar(Box<ColumnarTable>),
}

/// Heap or columnar relations and the MVCC view of one statement, shared by
/// the executor's scan providers and modification sinks.
struct HeapStore {
    data_dir: PathBuf,
    relations: BTreeMap<u32, TableStorage>,
    clog: Clog,
    snapshot: Snapshot,
    xid: TransactionId,
    command_id: CommandId,
    sink_oid: Oid,
    consumed: BTreeSet<Tid>,
    consumed_row_ids: BTreeSet<RowId>,
    dirty: BTreeSet<u32>,
    inserted: u64,
    updated: u64,
    deleted: u64,
}

/// Row counts produced by a modification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    inserted: u64,
    updated: u64,
    deleted: u64,
}

impl HeapStore {
    /// Scans a relation through the heap or the columnar MVCC path.
    fn scan_rows(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        column_count: usize,
        batch_size: usize,
    ) -> Result<Vec<Vec<Datum>>, DbError> {
        match method {
            AccessMethod::Heap => {
                let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Heap(table) = table else {
                    return Err(wrong_storage());
                };
                let tuples = table
                    .scan(&self.snapshot, &self.clog, self.xid)
                    .map_err(heap_error)?;
                Ok(tuples.into_iter().map(|tuple| tuple.values).collect())
            }
            AccessMethod::Columnar => {
                let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Columnar(table) = table else {
                    return Err(wrong_storage());
                };
                let request = ScanRequest::all(column_count).with_batch_size(batch_size);
                let context = MvccScan::new(&self.snapshot, &self.clog, self.xid);
                let mut scan = table
                    .scan_mvcc(&request, &context)
                    .map_err(columnar_error)?;
                let mut rows = Vec::new();
                while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                    rows.extend(batch.rows);
                }
                Ok(rows)
            }
        }
    }

    fn insert_row(&mut self, method: AccessMethod, row: &[Datum]) -> Result<(), DbError> {
        let oid = self.sink_oid;
        let xid = self.xid;
        let command_id = self.command_id;
        {
            let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
            match table {
                TableStorage::Heap(table) => {
                    table
                        .insert(HeapTupleHeader::new(xid, command_id), row)
                        .map_err(heap_error)?;
                }
                TableStorage::Columnar(table) => {
                    let rows = [row.to_vec()];
                    table
                        .insert_mvcc(xid, command_id, &rows)
                        .map_err(columnar_error)?;
                }
            }
        }
        self.inserted += 1;
        self.dirty.insert(oid.value());
        Ok(())
    }

    fn update_row(
        &mut self,
        method: AccessMethod,
        old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<(), DbError> {
        let oid = self.sink_oid;
        match method {
            AccessMethod::Heap => {
                let tid = self.find_heap_tid(old)?;
                let xid = self.xid;
                let command_id = self.command_id;
                let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Heap(table) = table else {
                    return Err(wrong_storage());
                };
                table
                    .update(tid, xid, command_id, &new)
                    .map_err(heap_error)?;
            }
            AccessMethod::Columnar => {
                let row_id = self.find_columnar_row_id(old)?;
                let xid = self.xid;
                let command_id = self.command_id;
                let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Columnar(table) = table else {
                    return Err(wrong_storage());
                };
                let updates = [(row_id, new)];
                table
                    .update_mvcc(xid, command_id, &updates)
                    .map_err(columnar_error)?;
            }
        }
        self.updated += 1;
        self.dirty.insert(oid.value());
        Ok(())
    }

    fn delete_row(&mut self, method: AccessMethod, row: &[Datum]) -> Result<(), DbError> {
        let oid = self.sink_oid;
        match method {
            AccessMethod::Heap => {
                let tid = self.find_heap_tid(row)?;
                let xid = self.xid;
                let command_id = self.command_id;
                let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Heap(table) = table else {
                    return Err(wrong_storage());
                };
                table.delete(tid, xid, command_id).map_err(heap_error)?;
            }
            AccessMethod::Columnar => {
                let row_id = self.find_columnar_row_id(row)?;
                let xid = self.xid;
                let command_id = self.command_id;
                let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Columnar(table) = table else {
                    return Err(wrong_storage());
                };
                table
                    .delete_mvcc(xid, command_id, &[row_id])
                    .map_err(columnar_error)?;
            }
        }
        self.deleted += 1;
        self.dirty.insert(oid.value());
        Ok(())
    }

    /// Finds the heap tuple a modification refers to, skipping rows already
    /// consumed by the same statement.
    fn find_heap_tid(&mut self, row: &[Datum]) -> Result<Tid, DbError> {
        let tuples = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                self.sink_oid,
                AccessMethod::Heap,
            )?;
            let TableStorage::Heap(table) = table else {
                return Err(wrong_storage());
            };
            table
                .scan(&self.snapshot, &self.clog, self.xid)
                .map_err(heap_error)?
        };
        tuples
            .into_iter()
            .find(|tuple| tuple.values == row && !self.consumed.contains(&tuple.tid))
            .map(|tuple| {
                self.consumed.insert(tuple.tid);
                tuple.tid
            })
            .ok_or_else(missing_row)
    }

    /// Finds the columnar row identifier for a visible row.
    fn find_columnar_row_id(&mut self, row: &[Datum]) -> Result<RowId, DbError> {
        let found = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                self.sink_oid,
                AccessMethod::Columnar,
            )?;
            let TableStorage::Columnar(table) = table else {
                return Err(wrong_storage());
            };
            let request = ScanRequest::all(table.column_count());
            let context = MvccScan::new(&self.snapshot, &self.clog, self.xid);
            let mut scan = table
                .scan_mvcc(&request, &context)
                .map_err(columnar_error)?;
            let mut found = None;
            while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                for (candidate, id) in batch.rows.iter().zip(&batch.row_ids) {
                    if candidate == row && !self.consumed_row_ids.contains(id) {
                        found = Some(*id);
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            found
        };
        match found {
            Some(id) => {
                self.consumed_row_ids.insert(id);
                Ok(id)
            }
            None => Err(missing_row()),
        }
    }
}

fn wrong_storage() -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        "relation storage does not match its access method",
    )
}

fn missing_row() -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        "the modified row disappeared from the relation",
    )
}

/// A [`TableProvider`] over one relation.
struct HeapProvider {
    store: Rc<RefCell<HeapStore>>,
    oid: Oid,
    schema: Vec<PlanColumn>,
    method: AccessMethod,
}

impl TableProvider for HeapProvider {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError> {
        let mut store = self.store.borrow_mut();
        let rows = store
            .scan_rows(self.oid, self.method, self.schema.len(), batch_size)
            .map_err(exec_from_db)?;
        Ok(Box::new(HeapCursor {
            rows,
            types: self.schema.iter().map(|column| column.type_oid).collect(),
            position: 0,
            batch_size: batch_size.max(1),
        }))
    }
}

/// A [`TableCursor`] over materialized relation rows.
struct HeapCursor {
    rows: Vec<Vec<Datum>>,
    types: Vec<u32>,
    position: usize,
    batch_size: usize,
}

impl TableCursor for HeapCursor {
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
        if self.position >= self.rows.len() {
            return Ok(None);
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(self.rows.len());
        let batch = Batch::from_rows(&self.rows[self.position..end], &self.types)?;
        self.position = end;
        Ok(Some(batch))
    }
}

/// A [`TableSink`] that writes through the selected access method using the
/// statement's MVCC identity.
struct HeapSink {
    store: Rc<RefCell<HeapStore>>,
    schema: Vec<PlanColumn>,
    method: AccessMethod,
}

impl TableSink for HeapSink {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn insert(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<Vec<Datum>>, ExecError> {
        let mut store = self.store.borrow_mut();
        for row in rows {
            store.insert_row(self.method, row).map_err(exec_from_db)?;
        }
        Ok(rows.to_vec())
    }

    fn update(&mut self, old: &[Datum], new: Vec<Datum>) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        let returned = new.clone();
        store
            .update_row(self.method, old, new)
            .map_err(exec_from_db)?;
        Ok(returned)
    }

    fn delete(&mut self, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        store.delete_row(self.method, row).map_err(exec_from_db)?;
        Ok(row.to_vec())
    }
}

impl EngineInner {
    /// Runs one statement for a session, opening and closing an implicit
    /// transaction when needed.
    fn run_context(
        &mut self,
        mut context: TxnContext,
        statement: Statement,
        batch_size: usize,
        access_method: &str,
    ) -> (TxnContext, Result<QueryResult, DbError>) {
        let write = is_write(&statement);
        let (implicit, command_id, snapshot) = match self.begin_statement(&mut context, write) {
            Ok(prepared) => prepared,
            Err(error) => {
                if !context.explicit {
                    context.clear();
                }
                return (context, Err(error));
            }
        };
        let current_xid = context.xid.unwrap_or(TransactionId::INVALID);

        let result = self.run(
            &statement,
            &snapshot,
            current_xid,
            command_id,
            batch_size.max(1),
            access_method,
        );

        self.end_statement(&mut context, implicit, result.is_ok());
        (context, result)
    }

    /// Prepares transaction state and a snapshot for one statement.
    fn begin_statement(
        &mut self,
        context: &mut TxnContext,
        write: bool,
    ) -> Result<(bool, CommandId, Snapshot), DbError> {
        let implicit = !context.open;
        if implicit {
            let repeatable_read = context.repeatable_read;
            context.begin(false, repeatable_read);
        }
        if write && context.xid.is_none() {
            context.xid = Some(self.assign_xid()?);
        }
        context.command_id = context.command_id.saturating_add(1);
        let command_id = CommandId::from_u32(context.command_id);
        let snapshot = match (&context.snapshot, context.repeatable_read) {
            (Some(snapshot), true) => {
                let mut snapshot = snapshot.clone();
                snapshot.set_curcid(command_id);
                snapshot
            }
            _ => {
                let snapshot = self.snapshot(command_id);
                if context.repeatable_read {
                    context.snapshot = Some(snapshot.clone());
                }
                snapshot
            }
        };
        Ok((implicit, command_id, snapshot))
    }

    /// Finishes an implicit transaction, leaving an explicit one open.
    fn end_statement(&mut self, context: &mut TxnContext, implicit: bool, success: bool) {
        if !implicit {
            return;
        }
        if success {
            let _ = self.commit(context);
        } else {
            let _ = self.abort(context);
        }
        context.clear();
    }

    fn assign_xid(&mut self) -> Result<TransactionId, DbError> {
        let xid = self.next_xid;
        self.next_xid = xid.next();
        self.clog
            .set_status(xid, TransactionStatus::InProgress)
            .map_err(mvcc_error)?;
        self.active.insert(xid.as_u32());
        Ok(xid)
    }

    fn snapshot(&self, command_id: CommandId) -> Snapshot {
        let xip: Vec<TransactionId> = self
            .active
            .iter()
            .map(|raw| TransactionId::from_u32(*raw))
            .collect();
        let xmin = xip.first().copied().unwrap_or(self.next_xid);
        Snapshot::new(xmin, self.next_xid, xip, command_id)
    }

    fn commit(&mut self, context: &TxnContext) -> Result<(), DbError> {
        if let Some(xid) = context.xid {
            self.clog
                .set_status(xid, TransactionStatus::Committed)
                .map_err(mvcc_error)?;
            self.active.remove(&xid.as_u32());
            self.clog.checkpoint().map_err(mvcc_error)?;
            write_next_xid(&self.next_xid_path, self.next_xid)?;
        }
        Ok(())
    }

    fn abort(&mut self, context: &TxnContext) -> Result<(), DbError> {
        if let Some(xid) = context.xid {
            self.clog
                .set_status(xid, TransactionStatus::Aborted)
                .map_err(mvcc_error)?;
            self.active.remove(&xid.as_u32());
            self.clog.checkpoint().map_err(mvcc_error)?;
            write_next_xid(&self.next_xid_path, self.next_xid)?;
        }
        Ok(())
    }

    fn run(
        &mut self,
        statement: &Statement,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        access_method: &str,
    ) -> Result<QueryResult, DbError> {
        match statement {
            Statement::CreateTable(create) => self.create_table(create, access_method),
            Statement::Select(_) => self.select(statement, snapshot, xid, batch_size),
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
                self.modify(statement, snapshot, xid, command_id, batch_size)
            }
            Statement::Explain(explain) => self.explain(&explain.statement),
            other => Err(DbError::feature_not_supported(statement_name(other))),
        }
    }

    // -- DDL ----------------------------------------------------------------

    fn create_table(
        &mut self,
        create: &CreateTableStmt,
        access_method: &str,
    ) -> Result<QueryResult, DbError> {
        let method = match access_method {
            "heap" => AccessMethod::Heap,
            "rustycolumnar" | "columnar" => AccessMethod::Columnar,
            other => {
                return Err(DbError::new(
                    "22023",
                    format!("unrecognized table access method \"{other}\""),
                ));
            }
        };
        if create.temporary {
            return Err(DbError::feature_not_supported("TEMPORARY tables"));
        }
        if !create.constraints.is_empty() {
            return Err(DbError::feature_not_supported("table constraints"));
        }
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();

        match self.catalog.relation_in(namespace, &name) {
            Ok(_) if create.if_not_exists => return Ok(QueryResult::command("CREATE TABLE")),
            Ok(_) => {
                return Err(DbError::new(
                    "42P07",
                    format!("relation \"{name}\" already exists"),
                ));
            }
            Err(_) => {}
        }

        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut relation =
            Relation::new(oid, &name, namespace, RelKind::Table, BOOTSTRAP_SUPERUSER)
                .map_err(catalog_error)?;
        relation.options = method.catalog_options();
        self.catalog.add_relation(relation).map_err(catalog_error)?;

        for (index, column) in create.columns.iter().enumerate() {
            let type_oid = column_type_oid(&column.type_name.words)?;
            let attnum = i16::try_from(index + 1).map_err(|_| {
                DbError::new("54000", format!("relation \"{name}\" has too many columns"))
            })?;
            let mut attribute = Attribute::new(&column.name.value, Oid::new(type_oid), attnum)
                .map_err(catalog_error)?;
            for constraint in &column.constraints {
                match &constraint.kind {
                    ColumnConstraintKind::NotNull => attribute.not_null = true,
                    ColumnConstraintKind::Null => {}
                    other => {
                        return Err(DbError::feature_not_supported(&format!(
                            "column constraint {}",
                            constraint_name(other)
                        )));
                    }
                }
            }
            self.catalog
                .add_attribute(oid, attribute)
                .map_err(catalog_error)?;
        }

        let storage = match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                TableStorage::Heap(Box::new(HeapTable::create(&path).map_err(heap_error)?))
            }
            AccessMethod::Columnar => {
                let path = columnar_path(&self.data_dir, oid.value());
                TableStorage::Columnar(Box::new(
                    ColumnarTable::create(&path, create.columns.len(), ColumnarOptions::default())
                        .map_err(columnar_error)?,
                ))
            }
        };
        self.relations.insert(oid.value(), storage);
        self.persist_relations()?;
        Ok(QueryResult::command("CREATE TABLE"))
    }

    fn resolve_namespace(&self, name: &ObjectName) -> Result<Oid, DbError> {
        let namespace = match name.parts.len() {
            1 => "public".to_owned(),
            2 => name.parts[0].value.clone(),
            _ => {
                return Err(DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "improper qualified name (too many dotted names)",
                ));
            }
        };
        self.catalog
            .namespace(&namespace)
            .map(|entry| entry.oid)
            .map_err(|_| {
                DbError::new(
                    sqlstate::INVALID_SCHEMA_NAME,
                    format!("schema \"{namespace}\" does not exist"),
                )
            })
    }

    // -- SELECT -------------------------------------------------------------

    fn select(
        &mut self,
        statement: &Statement,
        snapshot: &Snapshot,
        xid: TransactionId,
        batch_size: usize,
    ) -> Result<QueryResult, DbError> {
        let query = analyze(&self.catalog, statement).map_err(planner_error)?;
        let plan = plan_query(&query, &self.catalog).map_err(planner_error)?;
        let (batches, _) =
            self.execute_plan(&plan, snapshot, xid, CommandId::FIRST, batch_size, None)?;
        let fields = plan
            .schema()
            .iter()
            .map(|column| field_description(column.name.clone(), column.type_oid))
            .collect();
        let values = batch_rows(&batches);
        let tag = format!("SELECT {}", values.len());
        Ok(QueryResult::new(fields, values, tag))
    }

    fn explain(&mut self, statement: &Statement) -> Result<QueryResult, DbError> {
        let query = analyze(&self.catalog, statement).map_err(planner_error)?;
        let plan = plan_query(&query, &self.catalog).map_err(planner_error)?;
        let text = explain(&plan);
        Ok(QueryResult::new(
            vec![field_description("QUERY PLAN", oid::OID_TEXT)],
            text.lines()
                .map(|line| vec![Datum::Text(line.to_owned())])
                .collect(),
            "EXPLAIN".to_owned(),
        ))
    }

    // -- INSERT / UPDATE / DELETE -------------------------------------------

    fn modify(
        &mut self,
        statement: &Statement,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
    ) -> Result<QueryResult, DbError> {
        let query = analyze(&self.catalog, statement).map_err(planner_error)?;
        let plan = plan_query(&query, &self.catalog).map_err(planner_error)?;
        let (relation_oid, returning) = match &plan {
            Plan::Insert(node) => (node.relation_oid, &node.returning),
            Plan::Update(node) => (node.relation_oid, &node.returning),
            Plan::Delete(node) => (node.relation_oid, &node.returning),
            _ => {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "modification did not produce a data-modifying plan",
                ));
            }
        };
        let (batches, counts) = self.execute_plan(
            &plan,
            snapshot,
            xid,
            command_id,
            batch_size,
            Some(relation_oid),
        )?;
        let tag = match &plan {
            Plan::Insert(_) => format!("INSERT 0 {}", counts.inserted),
            Plan::Update(_) => format!("UPDATE {}", counts.updated),
            Plan::Delete(_) => format!("DELETE {}", counts.deleted),
            _ => String::new(),
        };
        Ok(QueryResult::new(
            returning_fields(returning),
            batch_rows(&batches),
            tag,
        ))
    }

    // -- plan execution -----------------------------------------------------

    fn execute_plan(
        &mut self,
        plan: &Plan,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        sink_oid: Option<Oid>,
    ) -> Result<(Vec<Batch>, Counts), DbError> {
        let relations = std::mem::take(&mut self.relations);
        let clog = std::mem::replace(&mut self.clog, Clog::in_memory());
        let store = Rc::new(RefCell::new(HeapStore {
            data_dir: self.data_dir.clone(),
            relations,
            clog,
            snapshot: snapshot.clone(),
            xid,
            command_id,
            sink_oid: sink_oid.unwrap_or(Oid::INVALID),
            consumed: BTreeSet::new(),
            consumed_row_ids: BTreeSet::new(),
            dirty: BTreeSet::new(),
            inserted: 0,
            updated: 0,
            deleted: 0,
        }));
        let result = run_executor(&self.catalog, plan, Rc::clone(&store), batch_size, sink_oid);
        let heap = match Rc::try_unwrap(store) {
            Ok(heap) => heap.into_inner(),
            Err(_) => {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "executor kept a reference to the heap store",
                ));
            }
        };
        self.relations = heap.relations;
        self.clog = heap.clog;
        let counts = Counts {
            inserted: heap.inserted,
            updated: heap.updated,
            deleted: heap.deleted,
        };
        for oid in heap.dirty {
            if let Some(TableStorage::Columnar(table)) = self.relations.get_mut(&oid) {
                table.flush().map_err(columnar_error)?;
            }
        }
        Ok((result?, counts))
    }

    // -- COPY ---------------------------------------------------------------

    fn copy_columns(&self, statement: &CopyStmt) -> Result<usize, DbError> {
        let (_, columns, _) = self.copy_shape(statement)?;
        Ok(columns.len())
    }

    fn copy_from_context(
        &mut self,
        mut context: TxnContext,
        statement: &CopyStmt,
        data: &[u8],
    ) -> (TxnContext, Result<u64, DbError>) {
        let (implicit, command_id, _) = match self.begin_statement(&mut context, true) {
            Ok(prepared) => prepared,
            Err(error) => {
                if !context.explicit {
                    context.clear();
                }
                return (context, Err(error));
            }
        };
        let xid = context.xid.unwrap_or(TransactionId::INVALID);
        let result = self.copy_rows_in(statement, data, xid, command_id);
        self.end_statement(&mut context, implicit, result.is_ok());
        (context, result)
    }

    fn copy_to_context(
        &mut self,
        mut context: TxnContext,
        statement: &CopyStmt,
    ) -> (TxnContext, Result<(Vec<u8>, u64), DbError>) {
        let (implicit, _, snapshot) = match self.begin_statement(&mut context, false) {
            Ok(prepared) => prepared,
            Err(error) => {
                if !context.explicit {
                    context.clear();
                }
                return (context, Err(error));
            }
        };
        let xid = context.xid.unwrap_or(TransactionId::INVALID);
        let result = self.copy_rows_out(statement, &snapshot, xid);
        self.end_statement(&mut context, implicit, result.is_ok());
        (context, result)
    }

    fn copy_rows_in(
        &mut self,
        statement: &CopyStmt,
        data: &[u8],
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<u64, DbError> {
        let options = copy_options(statement)?;
        let (relation_oid, columns, visible_count) = self.copy_shape(statement)?;
        let text = std::str::from_utf8(data)
            .map_err(|_| DbError::new("22021", "COPY data is not valid UTF-8"))?;
        let records = parse_copy_records(text, options, columns.len())?;
        let method = self.relation_method(relation_oid)?;
        let mut inserted = 0u64;
        for record in records {
            let mut full = vec![Datum::Null; visible_count];
            for (value, (position, type_oid, _)) in record.into_iter().zip(&columns) {
                full[*position] = text_to_datum(value, *type_oid)?;
            }
            let table = ensure_storage(&mut self.relations, &self.data_dir, relation_oid, method)?;
            match table {
                TableStorage::Heap(table) => {
                    table
                        .insert(HeapTupleHeader::new(xid, command_id), &full)
                        .map_err(heap_error)?;
                }
                TableStorage::Columnar(table) => {
                    let rows = [full];
                    table
                        .insert_mvcc(xid, command_id, &rows)
                        .map_err(columnar_error)?;
                }
            }
            inserted += 1;
        }
        if inserted > 0
            && let Some(TableStorage::Columnar(table)) =
                self.relations.get_mut(&relation_oid.value())
        {
            table.flush().map_err(columnar_error)?;
        }
        Ok(inserted)
    }

    fn copy_rows_out(
        &mut self,
        statement: &CopyStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<(Vec<u8>, u64), DbError> {
        let options = copy_options(statement)?;
        let (relation_oid, columns, _) = self.copy_shape(statement)?;
        let method = self.relation_method(relation_oid)?;
        let stored_rows: Vec<Vec<Datum>> = {
            let table = ensure_storage(&mut self.relations, &self.data_dir, relation_oid, method)?;
            match table {
                TableStorage::Heap(table) => table
                    .scan(snapshot, &self.clog, xid)
                    .map_err(heap_error)?
                    .into_iter()
                    .map(|tuple| tuple.values)
                    .collect(),
                TableStorage::Columnar(table) => {
                    let request = ScanRequest::all(table.column_count());
                    let context = MvccScan::new(snapshot, &self.clog, xid);
                    let mut scan = table
                        .scan_mvcc(&request, &context)
                        .map_err(columnar_error)?;
                    let mut rows = Vec::new();
                    while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                        rows.extend(batch.rows);
                    }
                    rows
                }
            }
        };
        let rows: Vec<Vec<Datum>> = stored_rows
            .into_iter()
            .map(|values| {
                columns
                    .iter()
                    .map(|(position, _, _)| values[*position].clone())
                    .collect()
            })
            .collect();
        let count = rows.len() as u64;
        let names: Vec<String> = columns.into_iter().map(|(_, _, name)| name).collect();
        Ok((format_copy_records(&rows, options, &names), count))
    }

    fn copy_shape(&self, statement: &CopyStmt) -> Result<CopyShape, DbError> {
        let namespace = self.resolve_namespace(&statement.table)?;
        let name = statement
            .table
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let relation = self
            .catalog
            .relation_in(namespace, &name)
            .map_err(|_| DbError::new("42P01", format!("relation \"{name}\" does not exist")))?;
        let visible: Vec<&Attribute> = relation.visible_attributes().collect();
        let selected: Vec<&Attribute> = if statement.columns.is_empty() {
            visible.clone()
        } else {
            let mut selected = Vec::with_capacity(statement.columns.len());
            for column in &statement.columns {
                selected.push(
                    relation
                        .attribute(&column.value)
                        .map_err(|_| DbError::undefined_column(&column.value))?,
                );
            }
            selected
        };
        let columns = selected
            .into_iter()
            .map(|attribute| {
                let position = visible
                    .iter()
                    .position(|candidate| candidate.attnum == attribute.attnum)
                    .unwrap_or(0);
                (position, attribute.type_oid.value(), attribute.name.clone())
            })
            .collect();
        Ok((relation.oid, columns, visible.len()))
    }

    fn relation_method(&self, relation_oid: Oid) -> Result<AccessMethod, DbError> {
        relation_access_method(&self.catalog, relation_oid)
    }

    // -- catalog metadata persistence --------------------------------------

    fn persist_relations(&self) -> Result<(), DbError> {
        let mut payload = Vec::new();
        for relation in self.catalog.relations() {
            if relation.is_system() {
                continue;
            }
            payload.push(b'R');
            put_u32(&mut payload, relation.oid.value());
            put_u32(&mut payload, relation.namespace.value());
            put_u32(&mut payload, relation.owner.value());
            payload.push(relation.relkind.code() as u8);
            put_str(&mut payload, &relation.options.access_method);
            put_str(&mut payload, &relation.name);
            for attribute in &relation.columns {
                payload.push(b'A');
                put_u32(&mut payload, relation.oid.value());
                payload.extend_from_slice(&attribute.attnum.to_le_bytes());
                put_u32(&mut payload, attribute.type_oid.value());
                payload.push(u8::from(attribute.not_null));
                put_str(&mut payload, &attribute.name);
            }
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(RELATIONS_MAGIC);
        put_u32(&mut bytes, RELATIONS_VERSION);
        bytes.extend_from_slice(&payload);
        let checksum = rusty_storage::crc32c(&bytes);
        put_u32(&mut bytes, checksum);
        write_atomic(&self.relations_path, &bytes)
    }
}

/// Compiles and drains a plan with the workspace executor.
fn run_executor(
    catalog: &Catalog,
    plan: &Plan,
    store: Rc<RefCell<HeapStore>>,
    batch_size: usize,
    sink_oid: Option<Oid>,
) -> Result<Vec<Batch>, DbError> {
    let snapshot = store.borrow().snapshot.clone();
    let mut executor = Executor::with_config(ExecConfig {
        batch_size: batch_size.max(1),
        work_mem: None,
        snapshot,
    });
    let mut oids = BTreeSet::new();
    collect_relation_oids(plan, &mut oids);
    for oid in oids {
        let relation_oid = Oid::new(oid);
        let schema = relation_schema(catalog, relation_oid)?;
        executor.register_provider(
            relation_oid,
            HeapProvider {
                store: Rc::clone(&store),
                oid: relation_oid,
                schema,
                method: relation_access_method(catalog, relation_oid)?,
            },
        );
    }
    if let Some(sink_oid) = sink_oid {
        let schema = relation_schema(catalog, sink_oid)?;
        executor.register_sink(
            sink_oid,
            HeapSink {
                store: Rc::clone(&store),
                schema,
                method: relation_access_method(catalog, sink_oid)?,
            },
        );
    }
    executor.execute(plan).map_err(exec_error)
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

/// Returns a relation's visible columns in storage order.
fn relation_schema(catalog: &Catalog, relation_oid: Oid) -> Result<Vec<PlanColumn>, DbError> {
    let relation = catalog
        .relation_by_oid(relation_oid)
        .map_err(catalog_error)?;
    Ok(relation
        .visible_attributes()
        .map(|attribute| PlanColumn::new(attribute.name.clone(), attribute.type_oid.value()))
        .collect())
}

/// Returns the access method recorded for a relation.
fn relation_access_method(catalog: &Catalog, relation_oid: Oid) -> Result<AccessMethod, DbError> {
    let relation = catalog
        .relation_by_oid(relation_oid)
        .map_err(catalog_error)?;
    Ok(AccessMethod::from_name(&relation.options.access_method))
}

/// Flattens executor batches into rows.
fn batch_rows(batches: &[Batch]) -> Vec<Vec<Datum>> {
    let mut rows = Vec::new();
    for batch in batches {
        rows.extend(batch.rows());
    }
    rows
}

fn exec_from_db(error: DbError) -> ExecError {
    ExecError::Plan(error.message)
}

fn columnar_error(error: rusty_columnar::TableError) -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        format!("columnar storage error: {error}"),
    )
}

fn exec_error(error: ExecError) -> DbError {
    DbError::new(error.sqlstate(), error.to_string())
}

/// The data format of a COPY operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyFormatKind {
    Text,
    Csv,
}

/// Parsed COPY options.
#[derive(Clone, Copy, Debug)]
struct CopyOptions {
    format: CopyFormatKind,
    delimiter: u8,
    header: bool,
}

fn copy_options(statement: &CopyStmt) -> Result<CopyOptions, DbError> {
    let mut options = CopyOptions {
        format: CopyFormatKind::Text,
        delimiter: b'\t',
        header: false,
    };
    let mut delimiter_set = false;
    for option in &statement.options {
        let name = option.name.to_ascii_uppercase();
        let value = option.value.as_deref();
        match name.as_str() {
            "FORMAT" => {
                options.format = match value.unwrap_or("").to_ascii_uppercase().as_str() {
                    "CSV" => CopyFormatKind::Csv,
                    "TEXT" => CopyFormatKind::Text,
                    other => {
                        return Err(DbError::feature_not_supported(&format!(
                            "COPY format {other}"
                        )));
                    }
                };
            }
            "CSV" => options.format = CopyFormatKind::Csv,
            "HEADER" => {
                options.header = value.is_none_or(|value| {
                    !matches!(value.to_ascii_lowercase().as_str(), "false" | "off" | "0")
                });
            }
            "DELIMITER" => {
                let value = value
                    .ok_or_else(|| DbError::new("42601", "COPY delimiter requires a value"))?;
                options.delimiter = *value
                    .as_bytes()
                    .first()
                    .ok_or_else(|| DbError::new("42601", "COPY delimiter must not be empty"))?;
                delimiter_set = true;
            }
            other => {
                return Err(DbError::feature_not_supported(&format!(
                    "COPY option {other}"
                )));
            }
        }
    }
    if options.format == CopyFormatKind::Csv && !delimiter_set {
        options.delimiter = b',';
    }
    Ok(options)
}

fn parse_copy_records(
    text: &str,
    options: CopyOptions,
    column_count: usize,
) -> Result<Vec<Vec<Option<String>>>, DbError> {
    let mut records = match options.format {
        CopyFormatKind::Text => parse_text_records(text, options.delimiter),
        CopyFormatKind::Csv => parse_csv_records(text, options.delimiter)?,
    };
    if options.header && !records.is_empty() {
        records.remove(0);
    }
    for record in &records {
        if record.len() != column_count {
            return Err(DbError::new(
                "22P04",
                format!(
                    "row has {} fields but COPY expects {column_count}",
                    record.len()
                ),
            ));
        }
    }
    Ok(records)
}

fn parse_text_records(text: &str, delimiter: u8) -> Vec<Vec<Option<String>>> {
    let delimiter = delimiter as char;
    text.lines()
        .map(|line| {
            line.split(delimiter)
                .map(copy_text_field)
                .collect::<Vec<Option<String>>>()
        })
        .collect()
}

fn copy_text_field(field: &str) -> Option<String> {
    if field == r"\N" {
        return None;
    }
    let mut out = String::new();
    let mut chars = field.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('v') => out.push('\u{b}'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    Some(out)
}

fn parse_csv_records(text: &str, delimiter: u8) -> Result<Vec<Vec<Option<String>>>, DbError> {
    let delimiter = delimiter as char;
    let mut chars = text.chars().peekable();
    let mut records = Vec::new();
    let mut record: Vec<Option<String>> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut in_quotes = false;

    while let Some(character) = chars.next() {
        if in_quotes {
            if character == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(character);
            }
            continue;
        }
        match character {
            '"' if field.is_empty() => {
                in_quotes = true;
                quoted = true;
            }
            '\n' => {
                record.push(csv_field(&mut field, quoted));
                quoted = false;
                records.push(std::mem::take(&mut record));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    record.push(csv_field(&mut field, quoted));
                    quoted = false;
                    records.push(std::mem::take(&mut record));
                } else {
                    field.push('\r');
                }
            }
            character if character == delimiter => {
                record.push(csv_field(&mut field, quoted));
                quoted = false;
            }
            other => field.push(other),
        }
    }
    if in_quotes {
        return Err(DbError::new(
            "22P04",
            "unterminated CSV quoted field in COPY data",
        ));
    }
    if !field.is_empty() || quoted || !record.is_empty() {
        record.push(csv_field(&mut field, quoted));
        records.push(record);
    }
    Ok(records)
}

fn csv_field(field: &mut String, quoted: bool) -> Option<String> {
    let value = std::mem::take(field);
    if !quoted && value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn text_to_datum(value: Option<String>, type_oid: u32) -> Result<Datum, DbError> {
    let Some(text) = value else {
        return Ok(Datum::Null);
    };
    if type_oid == oid::OID_TEXT {
        return Ok(Datum::Text(text));
    }
    cast(&Datum::Text(text), type_oid)
        .map_err(|error| DbError::new(error.sqlstate(), error.to_string()))
}

fn format_copy_records(rows: &[Vec<Datum>], options: CopyOptions, names: &[String]) -> Vec<u8> {
    let mut out = String::new();
    if options.header {
        let header: Vec<Datum> = names.iter().cloned().map(Datum::Text).collect();
        out.push_str(&format_copy_row(&header, options));
        out.push('\n');
    }
    for row in rows {
        out.push_str(&format_copy_row(row, options));
        out.push('\n');
    }
    out.into_bytes()
}

fn format_copy_row(row: &[Datum], options: CopyOptions) -> String {
    row.iter()
        .map(|value| format_copy_value(value, options))
        .collect::<Vec<String>>()
        .join(&(options.delimiter as char).to_string())
}

fn format_copy_value(value: &Datum, options: CopyOptions) -> String {
    match options.format {
        CopyFormatKind::Text => match value {
            Datum::Null => r"\N".to_owned(),
            other => escape_copy_text(&other.to_string(), options.delimiter),
        },
        CopyFormatKind::Csv => match value {
            Datum::Null => String::new(),
            other => escape_copy_csv(&other.to_string(), options.delimiter),
        },
    }
}

fn escape_copy_text(value: &str, delimiter: u8) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            character if character == delimiter as char => {
                out.push('\\');
                out.push(character);
            }
            other => out.push(other),
        }
    }
    out
}

fn escape_copy_csv(value: &str, delimiter: u8) -> String {
    let needs_quotes = value.is_empty()
        || value.chars().any(|character| {
            character == delimiter as char
                || character == '"'
                || character == '\n'
                || character == '\r'
        });
    if needs_quotes {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn returning_fields(
    target_list: &[rusty_planner::query::TargetEntry],
) -> Vec<rusty_pgwire::FieldDescription> {
    target_list
        .iter()
        .map(|entry| field_description(entry.name.clone(), entry.type_oid()))
        .collect()
}

fn is_write(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
    )
}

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
        Statement::Empty(_) => "empty statement",
    }
}

fn constraint_name(kind: &ColumnConstraintKind) -> &'static str {
    match kind {
        ColumnConstraintKind::NotNull => "NOT NULL",
        ColumnConstraintKind::Null => "NULL",
        ColumnConstraintKind::PrimaryKey => "PRIMARY KEY",
        ColumnConstraintKind::Unique => "UNIQUE",
        ColumnConstraintKind::Default(_) => "DEFAULT",
        ColumnConstraintKind::Check(_) => "CHECK",
        ColumnConstraintKind::References(_) => "REFERENCES",
        ColumnConstraintKind::Collate(_) => "COLLATE",
    }
}

/// Maps a SQL type name to its PostgreSQL type OID.
fn column_type_oid(words: &[String]) -> Result<u32, DbError> {
    let word = words
        .first()
        .map(|word| word.to_ascii_lowercase())
        .unwrap_or_default();
    let oid = match word.as_str() {
        "bool" | "boolean" => oid::OID_BOOL,
        "int2" | "smallint" => oid::OID_INT2,
        "int4" | "int" | "integer" => oid::OID_INT4,
        "int8" | "bigint" => oid::OID_INT8,
        "text" | "varchar" | "char" | "character" | "bpchar" | "name" => oid::OID_TEXT,
        "numeric" | "decimal" => oid::OID_NUMERIC,
        "float4" | "real" => oid::OID_FLOAT4,
        "float8" | "double" => oid::OID_FLOAT8,
        "date" => oid::OID_DATE,
        "timestamp" => oid::OID_TIMESTAMP,
        other => {
            return Err(DbError::feature_not_supported(&format!("type {other}")));
        }
    };
    Ok(oid)
}

fn relation_path(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("base").join(oid.to_string())
}

fn columnar_path(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("base").join(format!("{oid}_columnar"))
}

/// Opens (or creates) the storage of a relation using its access method.
fn ensure_storage<'a>(
    relations: &'a mut BTreeMap<u32, TableStorage>,
    data_dir: &Path,
    relation_oid: Oid,
    method: AccessMethod,
) -> Result<&'a mut TableStorage, DbError> {
    let oid = relation_oid.value();
    if let std::collections::btree_map::Entry::Vacant(entry) = relations.entry(oid) {
        let storage = match method {
            AccessMethod::Heap => {
                let path = relation_path(data_dir, oid);
                TableStorage::Heap(Box::new(if path.exists() {
                    HeapTable::open(&path).map_err(heap_error)?
                } else {
                    HeapTable::create(&path).map_err(heap_error)?
                }))
            }
            AccessMethod::Columnar => {
                let path = columnar_path(data_dir, oid);
                TableStorage::Columnar(Box::new(if path.exists() {
                    ColumnarTable::open(&path).map_err(columnar_error)?
                } else {
                    return Err(DbError::new(
                        sqlstate::INTERNAL_ERROR,
                        format!("columnar relation {oid} has no storage directory"),
                    ));
                }))
            }
        };
        entry.insert(storage);
    }
    relations.get_mut(&oid).ok_or_else(|| {
        DbError::new(
            sqlstate::INTERNAL_ERROR,
            format!("relation {oid} has no storage"),
        )
    })
}

// -- catalog snapshot ------------------------------------------------------

fn apply_snapshot(catalog: &mut Catalog, snapshot: &CatalogSnapshot) -> Result<(), DbError> {
    for namespace in &snapshot.namespaces {
        if catalog.namespace(&namespace.name).is_ok()
            || catalog.contains_oid(Oid::new(namespace.oid))
        {
            continue;
        }
        catalog
            .add_namespace(
                Namespace::new(
                    Oid::new(namespace.oid),
                    &namespace.name,
                    Oid::new(namespace.owner),
                )
                .map_err(catalog_error)?,
            )
            .map_err(catalog_error)?;
    }
    for role in &snapshot.roles {
        if catalog.role(&role.name).is_ok() || catalog.contains_oid(Oid::new(role.oid)) {
            continue;
        }
        catalog
            .add_role(
                RoleEntry::new(Oid::new(role.oid), &role.name)
                    .map_err(catalog_error)?
                    .with_superuser(role.superuser)
                    .with_inherit(role.inherit)
                    .with_login(role.login)
                    .with_connection_limit(role.connection_limit),
            )
            .map_err(catalog_error)?;
    }
    for database in &snapshot.databases {
        if catalog.database(&database.name).is_ok() || catalog.contains_oid(Oid::new(database.oid))
        {
            continue;
        }
        catalog
            .add_database(
                DatabaseEntry::new(
                    Oid::new(database.oid),
                    &database.name,
                    Oid::new(database.owner),
                )
                .map_err(catalog_error)?,
            )
            .map_err(catalog_error)?;
    }
    Ok(())
}

// -- relation metadata file ------------------------------------------------

fn read_relations_file(path: &Path) -> Result<Vec<Relation>, DbError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(path, &error)),
    };
    if bytes.len() < RELATIONS_MAGIC.len() + 4 + 4 {
        return Err(corrupt_relations(path, "file is truncated"));
    }
    let (body, checksum) = bytes.split_at(bytes.len() - 4);
    let stored = u32::from_le_bytes(checksum.try_into().expect("four-byte slice"));
    if rusty_storage::crc32c(body) != stored {
        return Err(corrupt_relations(path, "checksum mismatch"));
    }
    if &body[..8] != RELATIONS_MAGIC {
        return Err(corrupt_relations(path, "magic does not match"));
    }
    let version = u32::from_le_bytes(body[8..12].try_into().expect("four-byte slice"));
    if version != RELATIONS_VERSION {
        return Err(corrupt_relations(
            path,
            &format!("unsupported version {version}"),
        ));
    }
    let mut reader = RelationReader {
        bytes: &body[12..],
        position: 0,
    };
    let mut relations: BTreeMap<u32, Relation> = BTreeMap::new();
    while reader.position < reader.bytes.len() {
        match reader.u8()? {
            b'R' => {
                let oid = reader.u32()?;
                let namespace = reader.u32()?;
                let owner = reader.u32()?;
                let relkind = RelKind::from_code(char::from(reader.u8()?))
                    .ok_or_else(|| corrupt_relations(path, "unknown relation kind"))?;
                let access_method = reader.string()?;
                let name = reader.string()?;
                let mut relation = Relation::new(
                    Oid::new(oid),
                    &name,
                    Oid::new(namespace),
                    relkind,
                    Oid::new(owner),
                )
                .map_err(catalog_error)?;
                relation.options.access_method = access_method;
                relations.insert(oid, relation);
            }
            b'A' => {
                let relation = reader.u32()?;
                let attnum =
                    i16::from_le_bytes(reader.take(2)?.try_into().expect("two-byte slice"));
                let type_oid = reader.u32()?;
                let not_null = reader.u8()? != 0;
                let name = reader.string()?;
                let entry = relations
                    .get_mut(&relation)
                    .ok_or_else(|| corrupt_relations(path, "attribute precedes its relation"))?;
                entry
                    .add_attribute(
                        Attribute::new(&name, Oid::new(type_oid), attnum)
                            .map_err(catalog_error)?
                            .with_not_null(not_null),
                    )
                    .map_err(catalog_error)?;
            }
            other => {
                return Err(corrupt_relations(
                    path,
                    &format!("unknown record tag {other}"),
                ));
            }
        }
    }
    Ok(relations.into_values().collect())
}

struct RelationReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl RelationReader<'_> {
    fn take(&mut self, len: usize) -> Result<&[u8], DbError> {
        let end = self
            .position
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| DbError::new(sqlstate::INTERNAL_ERROR, "truncated relation metadata"))?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, DbError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, DbError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four-byte slice"),
        ))
    }

    fn string(&mut self) -> Result<String, DbError> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec()).map_err(|_| {
            DbError::new(
                sqlstate::INTERNAL_ERROR,
                "relation metadata contains invalid UTF-8",
            )
        })
    }
}

// -- small helpers ---------------------------------------------------------

fn put_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_str(buffer: &mut Vec<u8>, value: &str) {
    put_u32(buffer, value.len() as u32);
    buffer.extend_from_slice(value.as_bytes());
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), DbError> {
    let temporary = path.with_extension("tmp");
    {
        let mut file =
            fs::File::create(&temporary).map_err(|error| io_error(&temporary, &error))?;
        file.write_all(bytes)
            .map_err(|error| io_error(&temporary, &error))?;
        file.sync_all()
            .map_err(|error| io_error(&temporary, &error))?;
    }
    fs::rename(&temporary, path).map_err(|error| io_error(path, &error))
}

fn read_next_xid(path: &Path) -> Result<TransactionId, DbError> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .trim()
            .parse::<u32>()
            .map(TransactionId::from_u32)
            .map_err(|_| {
                DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    format!("invalid transaction id in {}", path.display()),
                )
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(TransactionId::FIRST_NORMAL)
        }
        Err(error) => Err(io_error(path, &error)),
    }
}

fn write_next_xid(path: &Path, xid: TransactionId) -> Result<(), DbError> {
    write_atomic(path, format!("{}\n", xid.as_u32()).as_bytes())
}

fn corrupt_relations(path: &Path, reason: &str) -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        format!("corrupt relation metadata {}: {reason}", path.display()),
    )
}

fn io_error(path: &Path, error: &std::io::Error) -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        format!("i/o error on {}: {error}", path.display()),
    )
}

fn catalog_error(error: CatalogError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, format!("catalog error: {error}"))
}

fn heap_error(error: rusty_heap::HeapError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, format!("storage error: {error}"))
}

fn mvcc_error(error: rusty_mvcc::MvccError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, format!("MVCC error: {error}"))
}

fn planner_error(error: PlannerError) -> DbError {
    let mut converted = DbError::new(error.code(), error.to_string());
    if let Some(position) = error.position() {
        converted = converted.with_position(i32::try_from(position).unwrap_or(1));
    }
    converted
}
