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
use std::sync::mpsc::{Receiver, Sender, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

use rusty_catalog::{
    Acl, Attribute, BOOTSTRAP_SUPERUSER, Catalog, CatalogError, CatalogStore, DatabaseEntry,
    ENCODING_UTF8, ForeignKeyAction, FunctionEntry, FunctionKind, IndexEntry, Namespace, ObjectAddress, Oid, PG_ATTRDEF_RELATION,
    PG_ATTRIBUTE_RELATION, PG_AUTHID_RELATION, PG_CLASS_RELATION, PG_DATABASE_RELATION,
    PG_DESCRIPTION_RELATION, PG_ENUM_RELATION, PG_INDEX_RELATION, PG_INHERITS_RELATION,
    PG_LANGUAGE_RELATION, PG_NAMESPACE_RELATION, PG_PARTITIONED_TABLE_RELATION, PG_POLICY_RELATION,
    PG_PROC_RELATION, PG_PUBLICATION_NAMESPACE_RELATION, PG_PUBLICATION_REL_RELATION,
    PG_PUBLICATION_RELATION, PG_REWRITE_RELATION, PG_STATISTIC_RELATION,
    PG_SUBSCRIPTION_REL_RELATION, PG_SUBSCRIPTION_RELATION, PG_TABLESPACE_RELATION,
    PG_TRIGGER_RELATION, PG_TYPE_RELATION, Privilege as CatalogPrivilege, Privileges as CatalogPrivileges,
    RelKind, Relation, RelationOptions, RelationStatistics, RoleEntry, TypeCategory, TypeEntry,
    Volatility, PUBLIC as ACL_PUBLIC,
};
use rusty_columnar::{
    ColumnarTable, MvccScan, RowId, ScanRequest, TableAm, TableOptions as ColumnarOptions,
};
use rusty_exec::{
    Batch, ExecConfig, ExecError, Executor, IndexProvider, KeyRange, TableCursor, TableProvider,
    TableSink, Tid as ExecTid, TidBitmap,
};
use rusty_funcs::{
    CatalogIntrospectData, Registry, SessionContext, cast, set_catalog_introspect_provider,
};
use rusty_heap::{HEAP_RMID, HeapPageImageRedo, HeapRedo, HeapTable, Tid};
use rusty_index::{BTreeIndex, OrdComparator};
use rusty_initdb::{CatalogSnapshot, read_snapshot, write_snapshot};
use rusty_mvcc::{Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus};
use rusty_planner::plan::{Plan, PlanColumn, Project};
use rusty_planner::query::TargetEntry;
use rusty_planner::{IndexRegistry, Planner, PlannerError, analyze, explain};
use rusty_plpgsql::{
    FunctionResolver, FunctionSignature, PlpgsqlFunction, Spi, SpiError, SpiPlan, SpiResult,
    TriggerContext, TriggerLevel, TriggerOp, TriggerResult, TriggerWhen,
};
use rusty_sql::ast::{
    AlterDatabaseAction, AlterDatabaseStmt, AlterDomainAction, AlterDomainStmt,
    AlterPolicyStmt, AlterPublicationAction,
    AlterPublicationStmt, AlterRoleAction, AlterRoleStmt, AlterSchemaAction, AlterSchemaStmt,
    AlterSequenceStmt, AlterSubscriptionAction, AlterSubscriptionStmt, AlterTableAction,
    Alias, AlterTableStmt, AlterTypeAction, AlterTypeStmt, AnalyzeStmt, ColumnConstraintKind,
    ColumnDef, ColumnRef, CommentStmt, CommonTableExpr, CopyStmt, CreateAggregateStmt, CreateCastStmt,
    CreateDatabaseStmt, CreateDomainStmt, CreateFunctionStmt, SecurityLabelStmt,
    CreateIndexStmt, CreateLanguageStmt, CreateMaterializedViewStmt, CreatePolicyStmt,
    CreatePublicationStmt, CreateRoleStmt, CreateSchemaStmt, CreateSequenceStmt,
    CreateSubscriptionStmt, CreateTableAsStmt, CreateTableStmt, CreateTablespaceStmt, AlterTablespaceStmt, AlterTablespaceAction,
    CreateTransformStmt, CreateTriggerStmt, CreateTypeStmt, CreateViewStmt, DoStmt, DropObjectType, DropStmt, Expr,
    ExprKind, FromItem, FromRelation, FunctionParamMode, GrantObjects, GrantStmt, GrantTarget, Ident, IndexColumn,
    InsertSource, Literal, ObjectName, PolicyCommand, RoleSpec,
    PublicationTarget, RawOption, RoleOption, SelectBody, SelectItem, SelectItemKind, SelectStmt,
    SequenceOptionKind, SetValue, SimpleSelect, Statement, TruncateStmt, LockStmt, TypeName,
    VacuumStmt, WithClause,
};
use rusty_storage::BufferPool;
use rusty_txn::{
    IsolationLevel, LockMode as TxnLockMode, LockOwner, LockRequest, LockTag, PreparedEntry,
    SavepointStack, SharedTransactions, WaitPolicy,
};
use rusty_types::Datum;
use rusty_types::typeio::TypeIo;
use rusty_types::oid;
use rusty_vacuum::{
    AutoVacuumAction, AutoVacuumConfig, TableActivity, VacuumDriver, VacuumOptions, VacuumParams,
};
use rusty_wal::{
    DEFAULT_SEGMENT_SIZE, Lsn, PAGE_IMAGE_RMID, ResourceManager, SegmentNaming, TimelineId,
    WalConfig, WalReader, WalWriter,
};

use crate::ddl::{
    DDL_FILE, DatabaseMeta, DdlState, DomainCheck, FunctionMeta, LanguageMeta, NamespaceMeta,
    PolicyMeta, RoleMeta, SequenceMeta, TableCheckMeta, TableForeignKeyMeta, TablespaceMeta,
    TriggerMeta, TypeAttribute, TypeMeta, UserTypeKind, ViewMeta, read_ddl_state,
    write_ddl_state,
};
use crate::dispatch::{QueryResult, field_description};
use crate::error::{DbError, sqlstate};
use crate::guc::{GucMap, GucSource};
use crate::state::SessionState;
use crate::stats::{self, StatsHandle};

#[path = "view_dml.rs"]
mod view_dml;

/// Catalog metadata file for user relations, stored in `global/`.
const RELATIONS_FILE: &str = "relations.catalog";
/// File holding the next transaction id, stored in `global/`.
const NEXT_XID_FILE: &str = "next_xid";
/// Database OID used in lock tags; the server hosts one database.
const DATABASE_OID: u32 = 1;
/// Magic that starts the relation metadata file.
const RELATIONS_MAGIC: &[u8; 8] = b"RUSTYREL";
/// Version of the relation metadata layout.
///
/// Version 2 adds inheritance and partition records; version 3 adds the
/// row-security flags; version 4 adds `relpages` and `reltuples`; older files
/// are still read for compatibility.
const RELATIONS_VERSION: u32 = 4;

/// Maximum number of live rows read per relation when `ANALYZE` builds
/// statistics. Larger relations are sampled from the first rows up to this cap.
const ANALYZE_SAMPLE_ROWS: usize = 30_000;

/// Per-session transaction state.
#[derive(Clone, Debug, Default)]
pub(crate) struct TxnContext {
    /// Whether a transaction is open (explicit or implicit).
    pub open: bool,
    /// Whether the client wrote `BEGIN`.
    pub explicit: bool,
    /// The transaction id, assigned on the first write or lock.
    pub xid: Option<TransactionId>,
    /// Snapshot kept for `REPEATABLE READ` and `SERIALIZABLE`.
    pub snapshot: Option<Snapshot>,
    /// Isolation level requested for the transaction.
    pub isolation: IsolationLevel,
    /// Whether the transaction is read-only.
    pub read_only: bool,
    /// Whether a serializable read-only transaction may wait for a safe
    /// snapshot.
    pub deferrable: bool,
    /// Current command id within the transaction.
    pub command_id: u32,
    /// Backend pid owning the session, used for temporary relations.
    pub backend_pid: i32,
    /// Savepoints created in the transaction.
    pub savepoints: SavepointStack,
    /// Relations locked by the transaction and the strongest mode taken.
    pub table_locks: BTreeMap<u32, TxnLockMode>,
    /// Authenticated user name, used as the owner of new objects.
    pub user: String,
    /// Current database name, recorded in catalog rows.
    pub database: String,
}

impl TxnContext {
    /// Starts a transaction context.
    pub(crate) fn begin(&mut self, explicit: bool, isolation: IsolationLevel) {
        if self.open {
            return;
        }
        self.open = true;
        self.explicit = explicit;
        self.xid = None;
        self.snapshot = None;
        self.isolation = isolation;
        self.read_only = false;
        self.deferrable = false;
        self.command_id = 0;
        self.savepoints.clear();
        self.table_locks.clear();
    }

    /// Clears the transaction context, keeping the session identity.
    pub(crate) fn clear(&mut self) {
        let backend_pid = self.backend_pid;
        let user = std::mem::take(&mut self.user);
        let database = std::mem::take(&mut self.database);
        *self = Self::default();
        self.backend_pid = backend_pid;
        self.user = user;
        self.database = database;
    }

    /// The savepoint nesting level, used as the lock level.
    pub(crate) fn level(&self) -> u32 {
        self.savepoints.level()
    }
}

/// Per-session sequence state used by `currval` and `lastval`.
#[derive(Clone, Debug, Default)]
pub(crate) struct SequenceSessionState {
    /// Last value returned by `nextval` for each sequence OID.
    pub values: BTreeMap<u32, i64>,
    /// Most recent value returned by `nextval` in the session.
    pub last_value: Option<i64>,
}

/// Runtime sequence state installed into the function registry while an
/// execution runs, so sequence calls evaluate once per row.
#[derive(Clone, Debug, Default)]
struct SequenceRuntime {
    /// Sequence metadata keyed by sequence OID.
    sequences: BTreeMap<u32, SequenceMeta>,
    /// Sequence relation names keyed by sequence OID.
    names: BTreeMap<u32, String>,
    /// Per-session sequence values for `currval` and `lastval`.
    sessions: BTreeMap<i32, SequenceSessionState>,
    /// Session executing the current statement.
    session_id: i32,
    /// Whether any sequence position changed.
    dirty: bool,
}

impl SequenceRuntime {
    /// Returns the stored name of a sequence, falling back to its OID.
    fn sequence_name(&self, oid: u32) -> String {
        self.names
            .get(&oid)
            .cloned()
            .unwrap_or_else(|| oid.to_string())
    }

    /// Evaluates one sequence function call.
    fn call(&mut self, name: &str, args: &[Datum]) -> Result<Datum, rusty_funcs::FuncError> {
        match name {
            "nextval" => {
                let oid = sequence_oid_arg(args.first())?;
                let sequence_name = self.sequence_name(oid);
                let value = self.next_value(oid, &sequence_name)?;
                let session = self.sessions.entry(self.session_id).or_default();
                session.values.insert(oid, value);
                session.last_value = Some(value);
                self.dirty = true;
                Ok(Datum::Int8(value))
            }
            "currval" => {
                let oid = sequence_oid_arg(args.first())?;
                let sequence_name = self.sequence_name(oid);
                match self
                    .sessions
                    .get(&self.session_id)
                    .and_then(|session| session.values.get(&oid))
                {
                    Some(value) => Ok(Datum::Int8(*value)),
                    None => Err(rusty_funcs::FuncError::Runtime {
                        sqlstate: "55000",
                        message: format!(
                            "currval of sequence \"{sequence_name}\" is not yet defined in this session"
                        ),
                    }),
                }
            }
            "setval" => {
                if args.len() != 2 && args.len() != 3 {
                    return Err(rusty_funcs::FuncError::Runtime {
                        sqlstate: "42883",
                        message: format!("function setval({} arguments) does not exist", args.len()),
                    });
                }
                let oid = sequence_oid_arg(args.first())?;
                let value = sequence_i64_arg(args.get(1), "bigint")?;
                let is_called = match args.get(2) {
                    Some(value) => sequence_bool_arg(value)?,
                    None => true,
                };
                let sequence_name = self.sequence_name(oid);
                let sequence = self
                    .sequences
                    .entry(oid)
                    .or_insert_with(|| SequenceMeta::new(oid));
                if value < sequence.min_value || value > sequence.max_value {
                    return Err(rusty_funcs::FuncError::Runtime {
                        sqlstate: "22003",
                        message: format!(
                            "setval: value {value} is out of bounds for sequence \"{sequence_name}\" ({}..{})",
                            sequence.min_value, sequence.max_value
                        ),
                    });
                }
                sequence.last_value = value;
                sequence.is_called = is_called;
                self.dirty = true;
                Ok(Datum::Int8(value))
            }
            "lastval" => match self
                .sessions
                .get(&self.session_id)
                .and_then(|session| session.last_value)
            {
                Some(value) => Ok(Datum::Int8(value)),
                None => Err(rusty_funcs::FuncError::Runtime {
                    sqlstate: "55000",
                    message: "lastval is not yet defined in this session".to_owned(),
                }),
            },
            other => Err(rusty_funcs::FuncError::Runtime {
                sqlstate: "42883",
                message: format!("function {other}() does not exist"),
            }),
        }
    }

    /// Advances one sequence.
    fn next_value(&mut self, oid: u32, name: &str) -> Result<i64, rusty_funcs::FuncError> {
        let sequence = self
            .sequences
            .entry(oid)
            .or_insert_with(|| SequenceMeta::new(oid));
        let value = if !sequence.is_called {
            sequence.last_value
        } else {
            let next = match sequence.last_value.checked_add(sequence.increment) {
                Some(next) => next,
                None if sequence.increment > 0 => {
                    if !sequence.cycle {
                        return Err(sequence_limit_func_error(sequence, name));
                    }
                    sequence.min_value
                }
                None => {
                    if !sequence.cycle {
                        return Err(sequence_limit_func_error(sequence, name));
                    }
                    sequence.max_value
                }
            };
            if sequence.increment > 0 {
                if next > sequence.max_value {
                    if sequence.cycle {
                        sequence.min_value
                    } else {
                        return Err(sequence_limit_func_error(sequence, name));
                    }
                } else {
                    next
                }
            } else if next < sequence.min_value {
                if sequence.cycle {
                    sequence.max_value
                } else {
                    return Err(sequence_limit_func_error(sequence, name));
                }
            } else {
                next
            }
        };
        sequence.last_value = value;
        sequence.is_called = true;
        Ok(value)
    }
}

/// Extracts a sequence OID from a runtime argument.
fn sequence_oid_arg(arg: Option<&Datum>) -> Result<u32, rusty_funcs::FuncError> {
    let invalid = || rusty_funcs::FuncError::Runtime {
        sqlstate: "22023",
        message: "invalid sequence name".to_owned(),
    };
    match arg {
        Some(Datum::Oid(value) | Datum::RegClass(rusty_types::catalog::RegClass(value))) => {
            Ok(*value)
        }
        Some(Datum::RegType(rusty_types::catalog::RegType(value))) => Ok(*value),
        Some(Datum::Int2(value)) => u32::try_from(*value).map_err(|_| invalid()),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| invalid()),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| invalid()),
        Some(Datum::Text(text)) => text.trim().parse::<u32>().map_err(|_| invalid()),
        _ => Err(invalid()),
    }
}

/// Extracts a 64-bit integer sequence argument.
fn sequence_i64_arg(
    arg: Option<&Datum>,
    expected: &str,
) -> Result<i64, rusty_funcs::FuncError> {
    let invalid = || rusty_funcs::FuncError::Runtime {
        sqlstate: "22P02",
        message: format!("invalid input syntax for type {expected}"),
    };
    match arg {
        Some(Datum::Int2(value)) => Ok(i64::from(*value)),
        Some(Datum::Int4(value)) => Ok(i64::from(*value)),
        Some(Datum::Int8(value)) => Ok(*value),
        Some(Datum::Text(text)) => text.trim().parse::<i64>().map_err(|_| invalid()),
        _ => Err(invalid()),
    }
}

/// Extracts a boolean sequence argument.
fn sequence_bool_arg(arg: &Datum) -> Result<bool, rusty_funcs::FuncError> {
    match arg {
        Datum::Bool(value) => Ok(*value),
        Datum::Text(text) => match text.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "on" | "1" | "yes" | "y" => Ok(true),
            "f" | "false" | "off" | "0" | "no" | "n" => Ok(false),
            other => Err(rusty_funcs::FuncError::Runtime {
                sqlstate: "22P02",
                message: format!("invalid input syntax for type boolean: \"{other}\""),
            }),
        },
        _ => Err(rusty_funcs::FuncError::Runtime {
            sqlstate: "22P02",
            message: "invalid input syntax for type boolean".to_owned(),
        }),
    }
}

/// Builds the sequence-exhaustion error raised by `nextval`.
fn sequence_limit_func_error(
    sequence: &SequenceMeta,
    name: &str,
) -> rusty_funcs::FuncError {
    if sequence.increment > 0 {
        rusty_funcs::FuncError::Runtime {
            sqlstate: "2200H",
            message: format!(
                "nextval: reached maximum value of sequence \"{name}\" ({})",
                sequence.max_value
            ),
        }
    } else {
        rusty_funcs::FuncError::Runtime {
            sqlstate: "2200H",
            message: format!(
                "nextval: reached minimum value of sequence \"{name}\" ({})",
                sequence.min_value
            ),
        }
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
    data_dir: PathBuf,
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

/// Summary of one autovacuum cycle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AutoVacuumReport {
    /// Relations analyzed by the cycle.
    pub analyzed: u64,
    /// Relations vacuumed by the cycle.
    pub vacuumed: u64,
    /// Relations whose maintenance failed.
    pub failed: u64,
}

/// Autovacuum watermarks for one relation, in cumulative statistics units.
#[derive(Clone, Copy, Debug, Default)]
struct AutoVacuumMarks {
    /// Total modifications (insert + update + delete) at the last analyze.
    modifications: u64,
    /// Total deletes at the last vacuum.
    deletes: u64,
    /// Total inserts at the last vacuum.
    inserts: u64,
}

/// One request handled by the engine thread.
enum Request {
    Open {
        data_dir: PathBuf,
        transactions: Arc<SharedTransactions>,
        stats: StatsHandle,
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
        session: SessionContext,
        reply: SyncSender<Result<Option<Vec<rusty_pgwire::FieldDescription>>, DbError>>,
    },
    UsesUserFunction {
        statement: Statement,
        reply: SyncSender<bool>,
    },
    CopyColumns {
        statement: CopyStmt,
        session: SessionContext,
        reply: SyncSender<Result<usize, DbError>>,
    },
    CopyFrom {
        context: TxnContext,
        statement: CopyStmt,
        data: Vec<u8>,
        session: SessionContext,
        reply: SyncSender<(TxnContext, Result<u64, DbError>)>,
    },
    CopyTo {
        context: TxnContext,
        statement: CopyStmt,
        session: SessionContext,
        reply: CopyToReply,
    },
    Execute {
        context: TxnContext,
        statement: Statement,
        params: Vec<rusty_types::Datum>,
        batch_size: usize,
        access_method: String,
        session: SessionContext,
        reply: SyncSender<(TxnContext, Result<QueryResult, DbError>)>,
    },
    Reindex {
        context: TxnContext,
        target: Option<String>,
        reply: SyncSender<(TxnContext, Result<QueryResult, DbError>)>,
    },
    AutoVacuum {
        config: AutoVacuumConfig,
        reply: SyncSender<Result<AutoVacuumReport, DbError>>,
    },
    DropTemporary {
        session_id: i32,
        reply: SyncSender<Result<(), DbError>>,
    },
    SessionSettings {
        database: String,
        user: String,
        reply: SyncSender<Result<Vec<(String, String)>, DbError>>,
    },
}

/// Action taken for a temporary table at the end of its transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnCommitAction {
    /// Keep the table and its rows (the default).
    PreserveRows,
    /// Delete all rows of the table.
    DeleteRows,
    /// Drop the table.
    Drop,
}

impl OnCommitAction {
    /// Parses an AST `ON COMMIT` action.
    fn parse(value: Option<&str>) -> Result<Self, DbError> {
        match value.map(|action| action.trim().to_ascii_uppercase()) {
            None => Ok(Self::PreserveRows),
            Some(action) if action == "PRESERVE ROWS" => Ok(Self::PreserveRows),
            Some(action) if action == "DELETE ROWS" => Ok(Self::DeleteRows),
            Some(action) if action == "DROP" => Ok(Self::Drop),
            Some(action) => Err(DbError::new(
                "42601",
                format!("unrecognized ON COMMIT action \"{action}\""),
            )),
        }
    }
}

pub(crate) struct EngineInner {
    data_dir: PathBuf,
    stats: StatsHandle,
    pub(crate) catalog: Catalog,
    transactions: Arc<SharedTransactions>,
    relations: BTreeMap<u32, TableStorage>,
    indexes: BTreeMap<u32, IndexStorage>,
    clog: Clog,
    next_xid: TransactionId,
    active: BTreeSet<u32>,
    temporary: BTreeMap<i32, BTreeSet<u32>>,
    temp_namespaces: BTreeMap<i32, String>,
    /// Pending `ON COMMIT` action of each temporary table, keyed by relation OID.
    temp_on_commit: BTreeMap<u32, OnCommitAction>,
    /// Transaction that created each temporary table, so rolling it back removes
    /// the table like PostgreSQL's transactional DDL.
    temp_create_xids: BTreeMap<u32, u32>,
    /// Relations created by an uncommitted transaction, keyed by relation OID
    /// with the creating xid. They are hidden from other transactions until
    /// that transaction commits.
    pending_relations: BTreeMap<u32, u32>,
    /// Transaction id of the statement currently executing, used to decide
    /// which pending relations are visible.
    current_xid: TransactionId,
    /// The search_path entries from the current session, without the implicit
    /// `pg_temp` prefix, used to choose where new unqualified objects go.
    session_search_path: Vec<String>,
    /// Per-session sequence values for `currval` and `lastval`.
    sequence_sessions: BTreeMap<i32, SequenceSessionState>,
    next_xid_path: PathBuf,
    relations_path: PathBuf,
    ddl_path: PathBuf,
    ddl: DdlState,
    /// `(type, language)` pairs accepted by `CREATE TRANSFORM`, kept in
    /// memory because there is no `pg_transform` catalog.
    transforms: BTreeSet<(String, String)>,
    /// Event trigger names, kept in memory because there is no event trigger
    /// catalog.
    event_triggers: BTreeSet<String>,
    /// Operator names accepted by `CREATE OPERATOR`, kept in memory because
    /// there is no operator catalog.
    operators: BTreeSet<String>,
    /// Current trigger recursion depth.
    trigger_depth: usize,
    /// Autovacuum watermarks, keyed by relation OID.
    autovacuum_marks: BTreeMap<u32, AutoVacuumMarks>,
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
    fn open_inner(
        data_dir: PathBuf,
        transactions: Arc<SharedTransactions>,
        stats: StatsHandle,
    ) -> Result<EngineInner, DbError> {
        set_catalog_introspect_dir(Some(&data_dir));
        let stats_for_provider = std::sync::Arc::clone(&stats);
        let provider: rusty_funcs::StatsProvider =
            std::sync::Arc::new(move || stats_for_provider.snapshot());
        rusty_funcs::set_stats_provider(Some(provider));
        for directory in ["base", "global", "pg_wal", "pg_xact"] {
            let path = data_dir.join(directory);
            fs::create_dir_all(&path).map_err(|error| io_error(&path, &error))?;
        }

        let catalog_store = CatalogStore::open(&data_dir).ok();
        let (mut catalog, store_next_xid) = match catalog_store {
            Some(store) => {
                let catalog = store.load_catalog();
                let next_xid = store.next_xid();
                (catalog, Some(next_xid))
            }
            None => {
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
                (catalog, None)
            }
        };
        add_system_aliases(&mut catalog)?;
        add_information_schema_relations(&mut catalog)?;
        crate::system_views::install(&mut catalog).map_err(catalog_error)?;
        let ddl_path = data_dir.join("global").join(DDL_FILE);
        let ddl = read_ddl_state(&ddl_path)?;
        apply_ddl_metadata_to_catalog(&mut catalog, &ddl)?;
        stats::install(&mut catalog).map_err(catalog_error)?;
        register_catalog(&stats, &catalog);

        let relations_path = data_dir.join("global").join(RELATIONS_FILE);
        let (stored, stored_indexes) = read_relations_file(&relations_path)?;
        let mut relations = BTreeMap::new();
        for relation in stored {
            let oid = relation.oid.value();
            if catalog.relation_by_oid(relation.oid).is_err() {
                let mut rel = relation.clone();
                let columns = std::mem::take(&mut rel.columns);
                catalog.add_relation(rel).map_err(catalog_error)?;
                for attribute in columns {
                    catalog
                        .add_attribute(relation.oid, attribute)
                        .map_err(catalog_error)?;
                }
            } else {
                merge_stored_relation(&mut catalog, &relation)?;
            }
            if !relation.parents.is_empty() {
                catalog
                    .set_relation_parents(relation.oid, relation.parents.clone())
                    .map_err(catalog_error)?;
            }
            if relation.partition_bound.is_some() {
                catalog
                    .set_partition_bound(relation.oid, relation.partition_bound.clone())
                    .map_err(catalog_error)?;
            }
            if relation.partition_key.is_some() {
                catalog
                    .set_partition_key(relation.oid, relation.partition_key.clone())
                    .map_err(catalog_error)?;
            }
            // Only tables and materialized views have storage of their own.
            if !matches!(relation.relkind, RelKind::Table | RelKind::MaterializedView) {
                continue;
            }
            if is_virtual_relation(relation.oid) {
                continue;
            }
            let method = AccessMethod::from_name(&relation.options.access_method);
            let storage = match method {
                AccessMethod::Heap => {
                    let path = relation_path(&data_dir, oid);
                    let table = open_heap_storage(&data_dir, oid, &path)?;
                    TableStorage::Heap(Box::new(table))
                }
                AccessMethod::Columnar => {
                    // Columnar storage has no WAL support; recovery is heap-only.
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
        for ((relation, attnum), expression) in &ddl.defaults {
            if catalog.relation_by_oid(Oid::new(*relation)).is_ok() {
                let _ = catalog.set_attribute_default(
                    Oid::new(*relation),
                    *attnum,
                    Some(expression.clone()),
                );
            }
        }
        for check in ddl.table_checks.values() {
            let constraint_oid = Oid::new(check.oid);
            if catalog.constraint_by_oid(constraint_oid).is_ok()
                || catalog.relation_by_oid(Oid::new(check.relation)).is_err()
            {
                continue;
            }
            let entry = rusty_catalog::ConstraintEntry::new(
                constraint_oid,
                &check.name,
                Oid::new(check.namespace),
                Oid::new(check.relation),
                rusty_catalog::ConstraintKind::Check,
            )
            .map_err(catalog_error)?
            .with_columns(check.columns.clone())
            .with_expression(check.expression.clone());
            catalog.add_constraint(entry).map_err(catalog_error)?;
        }
        for foreign_key in ddl.foreign_keys.values() {
            let constraint_oid = Oid::new(foreign_key.oid);
            if catalog.constraint_by_oid(constraint_oid).is_ok()
                || catalog.relation_by_oid(Oid::new(foreign_key.relation)).is_err()
                || catalog
                    .relation_by_oid(Oid::new(foreign_key.referenced_relation))
                    .is_err()
            {
                continue;
            }
            let entry = rusty_catalog::ConstraintEntry::new(
                constraint_oid,
                &foreign_key.name,
                Oid::new(foreign_key.namespace),
                Oid::new(foreign_key.relation),
                rusty_catalog::ConstraintKind::ForeignKey,
            )
            .map_err(catalog_error)?
            .with_columns(foreign_key.columns.clone())
            .with_referenced_relation(Oid::new(foreign_key.referenced_relation))
            .with_referenced_columns(foreign_key.referenced_columns.clone())
            .with_on_delete(foreign_key.on_delete)
            .with_on_update(foreign_key.on_update);
            catalog.add_constraint(entry).map_err(catalog_error)?;
        }
        apply_rel_acls_to_catalog(&mut catalog, &ddl);
        let system_relations: Vec<Relation> = catalog
            .relations()
            .filter(|relation| relation.is_system())
            .cloned()
            .collect();
        for relation in system_relations {
            let oid = relation.oid.value();
            if relations.contains_key(&oid) {
                continue;
            }
            if is_virtual_relation(relation.oid) {
                continue;
            }
            let path = data_dir.join("base").join("1").join(oid.to_string());
            let table = if path.exists() {
                HeapTable::open(&path).map_err(heap_error)?
            } else {
                HeapTable::create(&path).map_err(heap_error)?
            };
            relations.insert(oid, TableStorage::Heap(Box::new(table)));
        }

        let mut indexes = BTreeMap::new();
        for entry in stored_indexes {
            if catalog.index_by_oid(entry.oid).is_err() {
                catalog.add_index(entry.clone()).map_err(catalog_error)?;
            }
            let path = index_path(&data_dir, entry.oid.value());
            let btree = if path.exists() {
                BTreeIndex::open(&path).map_err(index_error)?
            } else {
                BTreeIndex::create(&path, entry.unique).map_err(index_error)?
            };
            indexes.insert(
                entry.oid.value(),
                IndexStorage::from_entry(entry, btree, &catalog),
            );
        }

        let clog = Clog::open(data_dir.join("pg_xact")).map_err(mvcc_error)?;
        let next_xid_path = data_dir.join("global").join(NEXT_XID_FILE);
        let mut next_xid = read_next_xid(&next_xid_path)?;
        if let Some(raw) = store_next_xid {
            let stored = TransactionId::from_u32(raw);
            if next_xid.is_older_than(stored) {
                next_xid = stored;
            }
        }
        let wal = WalWriter::create(data_dir.join("pg_wal"), WalConfig::default()).ok();
        let buffers = BufferPool::new(128);
        let initial_search_path: Vec<String> = catalog.search_path().to_vec();

        let mut inner = EngineInner {
            data_dir,
            stats,
            catalog,
            transactions,
            relations,
            indexes,
            clog,
            next_xid,
            active: BTreeSet::new(),
            temporary: BTreeMap::new(),
            temp_namespaces: BTreeMap::new(),
            temp_on_commit: BTreeMap::new(),
            temp_create_xids: BTreeMap::new(),
            pending_relations: BTreeMap::new(),
            current_xid: TransactionId::INVALID,
            session_search_path: initial_search_path,
            sequence_sessions: BTreeMap::new(),
            next_xid_path,
            relations_path,
            ddl_path,
            ddl,
            transforms: BTreeSet::new(),
            event_triggers: BTreeSet::new(),
            operators: BTreeSet::new(),
            trigger_depth: 0,
            autovacuum_marks: BTreeMap::new(),
            _wal: wal,
            _buffers: buffers,
        };
        inner.recover_prepared()?;
        inner.reconcile_indexes()?;
        inner.sync_acl_system_rows()?;
        inner.refresh_catalog_introspect();
        Ok(inner)
    }

    /// Opens a data directory in a dedicated engine thread.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the data directory cannot be opened.
    pub(crate) fn open(
        data_dir: PathBuf,
        transactions: Arc<SharedTransactions>,
        stats: StatsHandle,
    ) -> Result<Self, DbError> {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        thread::spawn(move || engine_loop(request_rx));
        let engine = Self {
            requests: Mutex::new(request_tx),
            data_dir: data_dir.clone(),
        };
        let (reply_tx, reply_rx) = sync_channel(0);
        engine.send(Request::Open {
            data_dir,
            transactions,
            stats,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())??;
        Ok(engine)
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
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
    pub(crate) fn begin(&self, context: &mut TxnContext, isolation: IsolationLevel) {
        context.begin(true, isolation);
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

    /// Returns the database then role parameter defaults for a new session.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the engine is no longer running.
    pub(crate) fn session_settings(
        &self,
        database: &str,
        user: &str,
    ) -> Result<Vec<(String, String)>, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::SessionSettings {
            database: database.to_owned(),
            user: user.to_owned(),
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())?
    }

    /// Drops the temporary relations of a finished session.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when a temporary relation cannot be removed.
    pub(crate) fn drop_temporary(&self, session_id: i32) -> Result<(), DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::DropTemporary {
            session_id,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())?
    }

    /// Runs one autovacuum cycle on the engine thread.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the engine is no longer running.
    pub(crate) fn run_autovacuum_cycle(
        &self,
        config: &AutoVacuumConfig,
    ) -> Result<AutoVacuumReport, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::AutoVacuum {
            config: config.clone(),
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())?
    }

    /// Returns the number of columns a `COPY` statement moves.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the relation or a named column does not exist.
    pub(crate) fn copy_columns(
        &self,
        statement: &CopyStmt,
        session: &SessionContext,
    ) -> Result<usize, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::CopyColumns {
            statement: statement.clone(),
            session: session.clone(),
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
        session: &SessionContext,
    ) -> Result<u64, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::CopyFrom {
            context: context.clone(),
            statement: statement.clone(),
            data: data.to_vec(),
            session: session.clone(),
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
        session: &SessionContext,
    ) -> Result<(Vec<u8>, u64), DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::CopyTo {
            context: context.clone(),
            statement: statement.clone(),
            session: session.clone(),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }

    /// Rebuilds one index, or every index, from visible rows.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] for an unknown index or a storage failure.
    pub(crate) fn reindex(
        &self,
        context: &mut TxnContext,
        target: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Reindex {
            context: context.clone(),
            target: target.map(str::to_owned),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }

    /// Returns whether `statement` calls a user-defined function.
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] when the engine thread is gone.
    pub(crate) fn uses_user_function(&self, statement: &Statement) -> Result<bool, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::UsesUserFunction {
            statement: statement.clone(),
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| engine_gone())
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
        session: &SessionContext,
    ) -> Result<Option<Vec<rusty_pgwire::FieldDescription>>, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Describe {
            statement: statement.clone(),
            session: session.clone(),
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
        params: &[rusty_types::Datum],
        batch_size: usize,
        access_method: &str,
        session: &SessionContext,
    ) -> Result<QueryResult, DbError> {
        let (reply_tx, reply_rx) = sync_channel(0);
        self.send(Request::Execute {
            context: context.clone(),
            statement: statement.clone(),
            params: params.to_vec(),
            batch_size,
            access_method: access_method.to_owned(),
            session: session.clone(),
            reply: reply_tx,
        })?;
        let (updated, result) = reply_rx.recv().map_err(|_| engine_gone())?;
        *context = updated;
        result
    }
}

/// Clears the thread-local session context and relation resolver installed for
/// one engine request.
struct SessionContextGuard;

impl Drop for SessionContextGuard {
    fn drop(&mut self) {
        rusty_funcs::set_session_context(None);
        rusty_funcs::set_relation_oid_resolver(None);
    }
}

/// Runs the engine thread: it owns the non-`Send` commit log and answers one
/// request at a time.
fn engine_loop(requests: Receiver<Request>) {
    let mut inner: Option<EngineInner> = None;
    while let Ok(request) = requests.recv() {
        match request {
            Request::Open {
                data_dir,
                transactions,
                stats,
                reply,
            } => {
                let result = match Engine::open_inner(data_dir, transactions, stats) {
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
            Request::Describe {
                statement,
                session,
                reply,
            } => {
                let result = match inner.as_mut() {
                    Some(inner) => {
                        inner.apply_session_catalog(&session);
                        let _guard = SessionContextGuard;
                        describe_statement(inner, &statement)
                    }
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
            }
            Request::UsesUserFunction { statement, reply } => {
                let result = match inner.as_ref() {
                    Some(inner) => crate::user_functions::statement_uses_function(
                        &inner.ddl.functions,
                        &inner.catalog,
                        &statement,
                    ),
                    None => false,
                };
                let _ = reply.send(result);
            }
            Request::CopyColumns {
                statement,
                session,
                reply,
            } => {
                let result = match inner.as_mut() {
                    Some(inner) => {
                        inner.apply_session_catalog(&session);
                        let _guard = SessionContextGuard;
                        inner.copy_columns(&statement, session.backend_pid)
                    }
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
            }
            Request::CopyFrom {
                context,
                statement,
                data,
                session,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => {
                        inner.apply_session_catalog(&session);
                        let _guard = SessionContextGuard;
                        inner.copy_from_context(context, &statement, &data)
                    }
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
            Request::CopyTo {
                context,
                statement,
                session,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => {
                        inner.apply_session_catalog(&session);
                        let _guard = SessionContextGuard;
                        inner.copy_to_context(context, &statement)
                    }
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
            Request::Execute {
                context,
                statement,
                params,
                batch_size,
                access_method,
                session,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => {
                        inner.apply_session_catalog(&session);
                        rusty_funcs::set_session_context(Some(session.clone()));
                        let _guard = SessionContextGuard;
                        let mut context = context;
                        context.user = session.user;
                        inner.run_context(context, statement, params, batch_size, &access_method)
                    }
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
            Request::Reindex {
                context,
                target,
                reply,
            } => {
                let outcome = match inner.as_mut() {
                    Some(inner) => inner.reindex_context(context, target.as_deref()),
                    None => (context, Err(engine_gone())),
                };
                let _ = reply.send(outcome);
            }
            Request::AutoVacuum { config, reply } => {
                let result = match inner.as_mut() {
                    Some(inner) => inner.autovacuum_cycle(&config),
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
            }
            Request::DropTemporary { session_id, reply } => {
                let result = match inner.as_mut() {
                    Some(inner) => inner.drop_temporary(session_id),
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
            }
            Request::SessionSettings {
                database,
                user,
                reply,
            } => {
                let result = match inner.as_ref() {
                    Some(inner) => Ok(inner.session_settings(&database, &user)),
                    None => Err(engine_gone()),
                };
                let _ = reply.send(result);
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
    let mut expanded = statement.clone();
    crate::user_functions::expand_statement(
        &inner.ddl.functions,
        &inner.catalog,
        &mut expanded,
        Some(crate::user_functions::ExpandOptions {
            params: Vec::new(),
            user: "postgres".to_owned(),
            database: "postgres".to_owned(),
            backend_pid: 0,
            plpgsql: crate::user_functions::PlpgsqlAction::Describe,
        }),
    )?;
    let statement = &expanded;
    match statement {
        Statement::CreateTable(_)
        | Statement::CreatePublication(_)
        | Statement::AlterPublication(_)
        | Statement::CreateSubscription(_)
        | Statement::AlterSubscription(_) => Ok(None),
        Statement::Explain(_) => Ok(Some(vec![field_description("QUERY PLAN", oid::OID_TEXT)])),
        Statement::Select(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_) => {
            let plan = inner.plan(statement, 0)?;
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

/// The key identifying a transform: the joined type words and the language
/// name, as PostgreSQL stores them in `pg_transform`.
fn transform_key(type_name: &TypeName, language: &str) -> (String, String) {
    (type_name.words.join(" "), language.to_owned())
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

    /// The `pg_am` OID recorded in `pg_class.relam`.
    fn am_oid(self) -> Oid {
        match self {
            Self::Heap => rusty_catalog::HEAP_AM,
            Self::Columnar => rusty_catalog::COLUMNAR_AM,
        }
    }
}

/// The storage of one relation.
#[derive(Debug)]
enum TableStorage {
    Heap(Box<HeapTable>),
    Columnar(Box<ColumnarTable>),
}

/// One stored index entry.
struct IndexRow {
    key: Vec<Datum>,
    tid: u64,
    xmin: TransactionId,
}

/// How one key column of an index is computed from a row.
#[derive(Clone, Debug)]
enum IndexKeySpec {
    /// A plain relation column at this position in the visible row.
    Column { position: usize },
    /// A SQL expression evaluated over the named relation columns.
    Expression { text: String },
}

/// A catalog index plus its B-tree and in-memory key image.
struct IndexStorage {
    entry: IndexEntry,
    btree: BTreeIndex<OrdComparator>,
    rows: Vec<IndexRow>,
    key_specs: Vec<IndexKeySpec>,
    column_names: Vec<String>,
}

impl IndexStorage {
    fn key_bytes(key: &[Datum]) -> Vec<u8> {
        encode_index_key(key)
    }

    fn insert(&mut self, key: Vec<Datum>, tid: u64, xmin: TransactionId) -> Result<(), DbError> {
        self.btree
            .insert(&Self::key_bytes(&key), rusty_index::Tid::new(tid))
            .map_err(index_error)?;
        self.rows.push(IndexRow { key, tid, xmin });
        Ok(())
    }

    fn delete(&mut self, key: &[Datum], tid: u64) -> Result<(), DbError> {
        let bytes = Self::key_bytes(key);
        self.btree
            .delete(&bytes, rusty_index::Tid::new(tid))
            .map_err(index_error)?;
        if let Some(position) = self
            .rows
            .iter()
            .position(|row| row.key == key && row.tid == tid)
        {
            self.rows.remove(position);
        }
        Ok(())
    }

    /// Builds a storage entry for `entry` against the current catalog.
    fn from_entry(entry: IndexEntry, btree: BTreeIndex<OrdComparator>, catalog: &Catalog) -> Self {
        let relation = catalog.relation_by_oid(entry.relation).ok();
        let column_names: Vec<String> = relation
            .map(|relation| {
                relation
                    .visible_attributes()
                    .map(|attribute| attribute.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut expression_index = 0;
        let mut key_specs = Vec::with_capacity(entry.columns.len());
        for attnum in &entry.columns {
            if *attnum == 0 {
                let text = entry
                    .expressions
                    .get(expression_index)
                    .cloned()
                    .unwrap_or_default();
                expression_index += 1;
                key_specs.push(IndexKeySpec::Expression { text });
            } else {
                let position = relation
                    .and_then(|relation| {
                        relation
                            .visible_attributes()
                            .position(|attribute| attribute.attnum == *attnum)
                    })
                    .unwrap_or(0);
                key_specs.push(IndexKeySpec::Column { position });
            }
        }
        Self {
            entry,
            btree,
            rows: Vec::new(),
            key_specs,
            column_names,
        }
    }
}

/// A generated column evaluated for each modified row.
#[derive(Clone, Debug)]
struct GeneratedColumnDef {
    /// Position of the column in the visible column order of the relation.
    position: usize,
    /// Column name, used in error messages.
    name: String,
    /// Generation expression text.
    expression: String,
    /// Target column type OID.
    type_oid: u32,
}

/// Evaluates all generated columns of a row in place.
fn evaluate_generated_columns(
    defs: &[GeneratedColumnDef],
    names: &[String],
    row: &mut [Datum],
) -> Result<(), DbError> {
    for def in defs {
        let value = eval_row_expr(&def.expression, names, row)?;
        let value = if value.is_null() || value.type_oid() == def.type_oid {
            value
        } else {
            cast(&value, def.type_oid)
                .map_err(|error| DbError::new(error.sqlstate(), error.to_string()))?
        };
        if let Some(slot) = row.get_mut(def.position) {
            *slot = value;
        } else {
            return Err(DbError::new(
                sqlstate::INTERNAL_ERROR,
                format!("generated column \"{}\" is missing from the row", def.name),
            ));
        }
    }
    Ok(())
}

/// A `CHECK` constraint evaluated against each modified row.
#[derive(Clone, Debug)]
struct CheckConstraint {
    relation: String,
    name: String,
    expression: String,
    columns: Vec<String>,
}

impl CheckConstraint {
    fn validate(&self, values: &[Datum]) -> Result<(), DbError> {
        if evaluate_check_expression(&self.expression, &self.columns, values, &self.name)? {
            Ok(())
        } else {
            Err(DbError::new(
                "23514",
                format!(
                    "new row for relation \"{}\" violates check constraint \"{}\"",
                    self.relation, self.name
                ),
            ))
        }
    }
}

/// A domain `NOT NULL` or `CHECK` constraint enforced against one column.
#[derive(Clone, Debug)]
struct DomainConstraint {
    /// Zero-based position of the column among the relation's visible columns.
    column: usize,
    /// Domain name, used in error messages.
    domain_name: String,
    /// Check constraint name, or `None` for the domain's NOT NULL constraint.
    check_name: Option<String>,
    /// Check expression text over `VALUE`.
    expression: String,
}

impl DomainConstraint {
    fn validate(&self, values: &[Datum]) -> Result<(), DbError> {
        let value = values.get(self.column).cloned().unwrap_or(Datum::Null);
        match &self.check_name {
            None => {
                if value.is_null() {
                    Err(DbError::new(
                        "23502",
                        format!("domain {} does not allow null values", self.domain_name),
                    ))
                } else {
                    Ok(())
                }
            }
            Some(check_name) => {
                if evaluate_check_expression(
                    &self.expression,
                    &["value".to_owned()],
                    &[value],
                    check_name,
                )? {
                    Ok(())
                } else {
                    Err(DbError::new(
                        "23514",
                        format!(
                            "value for domain {} violates check constraint \"{}\"",
                            self.domain_name, check_name
                        ),
                    ))
                }
            }
        }
    }
}

/// Runtime description of one relation used by foreign key enforcement.
#[derive(Clone, Debug)]
struct RelationRuntime {
    method: AccessMethod,
    attnums: Vec<i16>,
    names: Vec<String>,
    type_oids: Vec<u32>,
    defaults: Vec<Option<String>>,
}

impl RelationRuntime {
    fn position(&self, attnum: i16) -> Option<usize> {
        self.attnums
            .iter()
            .position(|candidate| *candidate == attnum)
    }
}

/// A foreign key constraint prepared for row-level enforcement.
#[derive(Clone, Debug)]
struct ForeignKeyDef {
    name: String,
    child_oid: u32,
    child_name: String,
    child_columns: Vec<usize>,
    child_types: Vec<u32>,
    child_defaults: Vec<Option<String>>,
    parent_oid: u32,
    parent_name: String,
    parent_columns: Vec<usize>,
    on_delete: ForeignKeyAction,
    on_update: ForeignKeyAction,
}

fn foreign_key_child_violation(relation: &str, name: &str) -> DbError {
    DbError::new(
        "23503",
        format!("insert or update on table \"{relation}\" violates foreign key constraint \"{name}\""),
    )
}

fn foreign_key_parent_violation(parent: &str, name: &str, child: &str) -> DbError {
    DbError::new(
        "23503",
        format!(
            "update or delete on table \"{parent}\" violates foreign key constraint \"{name}\" on table \"{child}\""
        ),
    )
}

fn extract_key(row: &[Datum], positions: &[usize]) -> Option<Vec<Datum>> {
    let mut key = Vec::with_capacity(positions.len());
    for position in positions {
        let value = row.get(*position)?;
        if value.is_null() {
            return None;
        }
        key.push(value.clone());
    }
    Some(key)
}

fn extract_values(row: &[Datum], positions: &[usize]) -> Vec<Datum> {
    positions
        .iter()
        .map(|position| row.get(*position).cloned().unwrap_or(Datum::Null))
        .collect()
}

fn key_matches(row: &[Datum], positions: &[usize], key: &[Datum]) -> bool {
    positions.len() == key.len()
        && positions
            .iter()
            .zip(key)
            .all(|(position, value)| row.get(*position) == Some(value))
}

fn foreign_key_default(foreign_key: &ForeignKeyDef, index: usize) -> Result<Datum, DbError> {
    let Some(expression) = foreign_key
        .child_defaults
        .get(index)
        .and_then(|default| default.as_deref())
    else {
        return Ok(Datum::Null);
    };
    let value = eval_constant_expr(expression)?;
    if value.is_null() {
        return Ok(value);
    }
    let type_oid = foreign_key
        .child_types
        .get(index)
        .copied()
        .unwrap_or(oid::OID_TEXT);
    if value.type_oid() == type_oid {
        return Ok(value);
    }
    cast(&value, type_oid).map_err(|error| DbError::new(error.sqlstate(), error.to_string()))
}

fn same_column_set(left: &[i16], right: &[i16]) -> bool {
    if left.is_empty() || left.len() != right.len() {
        return false;
    }
    let mut left = left.to_vec();
    let mut right = right.to_vec();
    left.sort_unstable();
    right.sort_unstable();
    left == right && !left.contains(&0)
}

fn visible_positions(relation: &Relation, columns: &[i16]) -> Result<Vec<usize>, DbError> {
    columns
        .iter()
        .map(|attnum| {
            relation
                .visible_attributes()
                .position(|attribute| attribute.attnum == *attnum)
                .ok_or_else(|| {
                    DbError::new(
                        sqlstate::INTERNAL_ERROR,
                        format!("column {attnum} of relation \"{}\" is missing", relation.name),
                    )
                })
        })
        .collect()
}

fn reference_action(action: Option<rusty_sql::ast::ReferenceAction>) -> ForeignKeyAction {
    match action {
        Some(rusty_sql::ast::ReferenceAction::Cascade) => ForeignKeyAction::Cascade,
        Some(rusty_sql::ast::ReferenceAction::Restrict) => ForeignKeyAction::Restrict,
        Some(rusty_sql::ast::ReferenceAction::NoAction) | None => ForeignKeyAction::NoAction,
        Some(rusty_sql::ast::ReferenceAction::SetNull) => ForeignKeyAction::SetNull,
        Some(rusty_sql::ast::ReferenceAction::SetDefault) => ForeignKeyAction::SetDefault,
    }
}

/// The command whose row-level security policies apply to a scan or write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RlsCommand {
    Select,
    Insert,
    Update,
    Delete,
}

impl RlsCommand {
    fn as_str(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }
}

/// Row-level security state of one relation for the current statement.
#[derive(Clone, Debug)]
struct RlsRelation {
    /// Relation name used in violation messages.
    name: String,
    /// Visible column names in storage order.
    columns: Vec<String>,
    /// Policies of the relation that apply to the current role.
    policies: Vec<PolicyMeta>,
    /// Effective role name used when evaluating policy expressions.
    current_user: String,
}

/// Heap or columnar relations and the MVCC view of one statement, shared by
/// the executor's scan providers and modification sinks.
struct HeapStore {
    data_dir: PathBuf,
    stats: StatsHandle,
    backend_pid: i32,
    relations: BTreeMap<u32, TableStorage>,
    indexes: BTreeMap<u32, IndexStorage>,
    check_constraints: BTreeMap<u32, Vec<CheckConstraint>>,
    domain_constraints: BTreeMap<u32, Vec<DomainConstraint>>,
    generated_columns: BTreeMap<u32, Vec<GeneratedColumnDef>>,
    relation_runtime: BTreeMap<u32, RelationRuntime>,
    rls: BTreeMap<u32, RlsRelation>,
    foreign_keys: Vec<ForeignKeyDef>,
    sequence_rows: BTreeMap<u32, Vec<Vec<Datum>>>,
    virtual_rows: BTreeMap<u32, Vec<Vec<Datum>>>,
    clog: Clog,
    snapshot: Snapshot,
    xid: TransactionId,
    command_id: CommandId,
    sink_oid: Oid,
    consumed: BTreeSet<(u32, Tid)>,
    consumed_row_ids: BTreeSet<(u32, RowId)>,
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
        command: RlsCommand,
    ) -> Result<Vec<Vec<Datum>>, DbError> {
        Ok(self
            .scan_rows_with_tids(oid, method, column_count, batch_size, command)?
            .into_iter()
            .map(|(row, _)| row)
            .collect())
    }

    /// Scans a relation, keeping the encoded tuple identifier of each row.
    fn scan_rows_with_tids(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        column_count: usize,
        batch_size: usize,
        command: RlsCommand,
    ) -> Result<Vec<(Vec<Datum>, u64)>, DbError> {
        if let Some(relation) = stats::builtin_relation(oid.value()) {
            let rows = self.stats.rows_for(relation.kind);
            return Ok(rows.into_iter().map(|row| (row, 0)).collect());
        }
        if let Some(rows) = self.sequence_rows.get(&oid.value()) {
            return Ok(rows.iter().cloned().map(|row| (row, 0)).collect());
        }
        if let Some(rows) = self.virtual_rows.get(&oid.value()) {
            return Ok(rows.iter().cloned().map(|row| (row, 0)).collect());
        }
        let rows = match method {
            AccessMethod::Heap => {
                let (tuples, blocks) = {
                    let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                    let TableStorage::Heap(table) = table else {
                        return Err(wrong_storage());
                    };
                    let blocks = u64::from(table.nblocks());
                    let tuples = table
                        .scan(&self.snapshot, &self.clog, self.xid)
                        .map_err(heap_error)?;
                    (tuples, blocks)
                };
                self.stats
                    .record_table_scan(oid.value(), tuples.len() as u64, blocks.max(1));
                self.stats
                    .acquire_relation_lock(self.backend_pid, oid.value(), "AccessShareLock");
                tuples
                    .into_iter()
                    .map(|tuple| (tuple.values, encode_heap_tid(tuple.tid)))
                    .collect()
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
                    for (row, id) in batch.rows.into_iter().zip(batch.row_ids) {
                        rows.push((row, encode_row_id(id)));
                    }
                }
                self.stats.record_table_scan(
                    oid.value(),
                    rows.len() as u64,
                    rows.len().div_ceil(1024) as u64,
                );
                self.stats
                    .acquire_relation_lock(self.backend_pid, oid.value(), "AccessShareLock");
                rows
            }
        };
        self.filter_rls_rows(oid, rows, command)
    }

    /// Filters scanned rows through the relation's row-level security
    /// `USING` policies for `command`.
    fn filter_rls_rows(
        &self,
        oid: Oid,
        rows: Vec<(Vec<Datum>, u64)>,
        command: RlsCommand,
    ) -> Result<Vec<(Vec<Datum>, u64)>, DbError> {
        let Some(rls) = self.rls.get(&oid.value()) else {
            return Ok(rows);
        };
        let mut visible = Vec::with_capacity(rows.len());
        for (row, tid) in rows {
            if rls_row_visible(rls, &row, command)? {
                visible.push((row, tid));
            }
        }
        Ok(visible)
    }

    /// Validates a new or updated row against the relation's row-level
    /// security `WITH CHECK` policies.
    fn check_rls_with_check(
        &self,
        oid: Oid,
        row: &[Datum],
        command: RlsCommand,
    ) -> Result<(), DbError> {
        check_rls_with_check_row(&self.rls, oid, row, command)
    }

    /// Returns a snapshot that sees this transaction's changes from the
    /// current command, used for foreign key lookups and actions.
    fn own_snapshot(&self) -> Snapshot {
        let mut snapshot = self.snapshot.clone();
        snapshot.set_curcid(CommandId::from_u32(
            self.command_id.as_u32().saturating_add(1),
        ));
        snapshot
    }

    fn runtime_for(&self, oid: Oid) -> Result<RelationRuntime, DbError> {
        self.relation_runtime
            .get(&oid.value())
            .cloned()
            .ok_or_else(|| {
                DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    format!("relation OID {} is not open", oid.value()),
                )
            })
    }

    /// Scans all rows visible to `snapshot`, keeping raw tuple / row ids.
    fn scan_relation_rows_with_tids(
        &mut self,
        oid: Oid,
        snapshot: &Snapshot,
    ) -> Result<Vec<(Vec<Datum>, u64)>, DbError> {
        let runtime = self.runtime_for(oid)?;
        match runtime.method {
            AccessMethod::Heap => {
                let table = ensure_storage(
                    &mut self.relations,
                    &self.data_dir,
                    oid,
                    AccessMethod::Heap,
                )?;
                let TableStorage::Heap(table) = table else {
                    return Err(wrong_storage());
                };
                Ok(table
                    .scan(snapshot, &self.clog, self.xid)
                    .map_err(heap_error)?
                    .into_iter()
                    .map(|tuple| (tuple.values, encode_heap_tid(tuple.tid)))
                    .collect())
            }
            AccessMethod::Columnar => {
                let table = ensure_storage(
                    &mut self.relations,
                    &self.data_dir,
                    oid,
                    AccessMethod::Columnar,
                )?;
                let TableStorage::Columnar(table) = table else {
                    return Err(wrong_storage());
                };
                let request = ScanRequest::all(table.column_count());
                let context = MvccScan::new(snapshot, &self.clog, self.xid);
                let mut scan = table
                    .scan_mvcc(&request, &context)
                    .map_err(columnar_error)?;
                let mut rows = Vec::new();
                while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                    for (row, id) in batch.rows.into_iter().zip(batch.row_ids) {
                        rows.push((row, encode_row_id(id)));
                    }
                }
                Ok(rows)
            }
        }
    }

    fn parent_row_exists(
        &mut self,
        foreign_key: &ForeignKeyDef,
        key: &[Datum],
    ) -> Result<bool, DbError> {
        let snapshot = self.own_snapshot();
        let rows =
            self.scan_relation_rows_with_tids(Oid::new(foreign_key.parent_oid), &snapshot)?;
        Ok(rows
            .iter()
            .any(|(row, _)| key_matches(row, &foreign_key.parent_columns, key)))
    }

    fn check_row_foreign_keys(&mut self, relation: Oid, row: &[Datum]) -> Result<(), DbError> {
        let definitions: Vec<ForeignKeyDef> = self
            .foreign_keys
            .iter()
            .filter(|foreign_key| foreign_key.child_oid == relation.value())
            .cloned()
            .collect();
        for foreign_key in definitions {
            let Some(key) = extract_key(row, &foreign_key.child_columns) else {
                continue;
            };
            let mut exists = self.parent_row_exists(&foreign_key, &key)?;
            if !exists && foreign_key.parent_oid == relation.value() {
                exists = extract_key(row, &foreign_key.parent_columns).as_deref()
                    == Some(key.as_slice());
            }
            if !exists {
                return Err(foreign_key_child_violation(
                    &foreign_key.child_name,
                    &foreign_key.name,
                ));
            }
        }
        Ok(())
    }

    fn matching_referencing_rows(
        &mut self,
        foreign_key: &ForeignKeyDef,
        parent_key: &[Datum],
    ) -> Result<Vec<(Vec<Datum>, u64)>, DbError> {
        let snapshot = self.own_snapshot();
        let rows =
            self.scan_relation_rows_with_tids(Oid::new(foreign_key.child_oid), &snapshot)?;
        Ok(rows
            .into_iter()
            .filter(|(row, _)| {
                extract_key(row, &foreign_key.child_columns).as_deref() == Some(parent_key)
            })
            .collect())
    }

    fn check_parent_delete_restrict(
        &mut self,
        relation: Oid,
        row: &[Datum],
    ) -> Result<(), DbError> {
        let definitions: Vec<ForeignKeyDef> = self
            .foreign_keys
            .iter()
            .filter(|foreign_key| {
                foreign_key.parent_oid == relation.value()
                    && matches!(
                        foreign_key.on_delete,
                        ForeignKeyAction::NoAction | ForeignKeyAction::Restrict
                    )
            })
            .cloned()
            .collect();
        for foreign_key in definitions {
            let Some(key) = extract_key(row, &foreign_key.parent_columns) else {
                continue;
            };
            if !self
                .matching_referencing_rows(&foreign_key, &key)?
                .is_empty()
            {
                return Err(foreign_key_parent_violation(
                    &foreign_key.parent_name,
                    &foreign_key.name,
                    &foreign_key.child_name,
                ));
            }
        }
        Ok(())
    }

    fn check_parent_update_restrict(
        &mut self,
        relation: Oid,
        old: &[Datum],
        new: &[Datum],
    ) -> Result<(), DbError> {
        let definitions: Vec<ForeignKeyDef> = self
            .foreign_keys
            .iter()
            .filter(|foreign_key| {
                foreign_key.parent_oid == relation.value()
                    && matches!(
                        foreign_key.on_update,
                        ForeignKeyAction::NoAction | ForeignKeyAction::Restrict
                    )
            })
            .cloned()
            .collect();
        for foreign_key in definitions {
            let Some(old_key) = extract_key(old, &foreign_key.parent_columns) else {
                continue;
            };
            let new_values = extract_values(new, &foreign_key.parent_columns);
            if old_key == new_values {
                continue;
            }
            if !self
                .matching_referencing_rows(&foreign_key, &old_key)?
                .is_empty()
            {
                return Err(foreign_key_parent_violation(
                    &foreign_key.parent_name,
                    &foreign_key.name,
                    &foreign_key.child_name,
                ));
            }
        }
        Ok(())
    }

    fn run_parent_update_actions(
        &mut self,
        relation: Oid,
        old: &[Datum],
        new: &[Datum],
    ) -> Result<(), DbError> {
        let definitions: Vec<ForeignKeyDef> = self
            .foreign_keys
            .iter()
            .filter(|foreign_key| {
                foreign_key.parent_oid == relation.value()
                    && matches!(
                        foreign_key.on_update,
                        ForeignKeyAction::Cascade
                            | ForeignKeyAction::SetNull
                            | ForeignKeyAction::SetDefault
                    )
            })
            .cloned()
            .collect();
        for foreign_key in definitions {
            let Some(old_key) = extract_key(old, &foreign_key.parent_columns) else {
                continue;
            };
            let new_values = extract_values(new, &foreign_key.parent_columns);
            if old_key == new_values {
                continue;
            }
            let children = self.matching_referencing_rows(&foreign_key, &old_key)?;
            for (row, raw_tid) in children {
                let mut updated = row.clone();
                match foreign_key.on_update {
                    ForeignKeyAction::Cascade => {
                        for (index, position) in foreign_key.child_columns.iter().enumerate() {
                            updated[*position] = new_values
                                .get(index)
                                .cloned()
                                .unwrap_or(Datum::Null);
                        }
                    }
                    ForeignKeyAction::SetNull => {
                        for position in &foreign_key.child_columns {
                            updated[*position] = Datum::Null;
                        }
                    }
                    ForeignKeyAction::SetDefault => {
                        for (index, position) in foreign_key.child_columns.iter().enumerate() {
                            updated[*position] = foreign_key_default(&foreign_key, index)?;
                        }
                    }
                    ForeignKeyAction::NoAction | ForeignKeyAction::Restrict => {}
                }
                self.apply_update_at(
                    Oid::new(foreign_key.child_oid),
                    self.runtime_for(Oid::new(foreign_key.child_oid))?.method,
                    Some(raw_tid),
                    &row,
                    updated,
                )?;
            }
        }
        Ok(())
    }

    fn run_parent_delete_actions(
        &mut self,
        relation: Oid,
        row: &[Datum],
    ) -> Result<(), DbError> {
        let definitions: Vec<ForeignKeyDef> = self
            .foreign_keys
            .iter()
            .filter(|foreign_key| {
                foreign_key.parent_oid == relation.value()
                    && matches!(
                        foreign_key.on_delete,
                        ForeignKeyAction::Cascade
                            | ForeignKeyAction::SetNull
                            | ForeignKeyAction::SetDefault
                    )
            })
            .cloned()
            .collect();
        for foreign_key in definitions {
            let Some(old_key) = extract_key(row, &foreign_key.parent_columns) else {
                continue;
            };
            let children = self.matching_referencing_rows(&foreign_key, &old_key)?;
            for (child_row, raw_tid) in children {
                let child_oid = Oid::new(foreign_key.child_oid);
                let method = self.runtime_for(child_oid)?.method;
                match foreign_key.on_delete {
                    ForeignKeyAction::Cascade => {
                        self.apply_delete_at(child_oid, method, Some(raw_tid), &child_row)?;
                    }
                    ForeignKeyAction::SetNull => {
                        let mut updated = child_row.clone();
                        for position in &foreign_key.child_columns {
                            updated[*position] = Datum::Null;
                        }
                        self.apply_update_at(
                            child_oid,
                            method,
                            Some(raw_tid),
                            &child_row,
                            updated,
                        )?;
                    }
                    ForeignKeyAction::SetDefault => {
                        let mut updated = child_row.clone();
                        for (index, position) in foreign_key.child_columns.iter().enumerate() {
                            updated[*position] = foreign_key_default(&foreign_key, index)?;
                        }
                        self.apply_update_at(
                            child_oid,
                            method,
                            Some(raw_tid),
                            &child_row,
                            updated,
                        )?;
                    }
                    ForeignKeyAction::NoAction | ForeignKeyAction::Restrict => {}
                }
            }
        }
        Ok(())
    }

    fn storage_insert(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        row: &[Datum],
    ) -> Result<(), DbError> {
        let xid = self.xid;
        let command_id = self.command_id;
        let mut raw_tid = {
            let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
            match table {
                TableStorage::Heap(table) => {
                    let tid = table
                        .insert(HeapTupleHeader::new(xid, command_id), row)
                        .map_err(heap_error)?;
                    encode_heap_tid(tid)
                }
                TableStorage::Columnar(table) => {
                    let rows = [row.to_vec()];
                    table
                        .insert_mvcc(xid, command_id, &rows)
                        .map_err(columnar_error)?;
                    u64::MAX
                }
            }
        };
        if method == AccessMethod::Columnar {
            raw_tid = encode_row_id(self.flush_and_locate_columnar(oid, row)?);
        }
        self.index_add(oid, row, raw_tid, xid)?;
        self.dirty.insert(oid.value());
        self.stats.record_modification(oid.value(), 1, 0, 0);
        self.stats
            .acquire_relation_lock(self.backend_pid, oid.value(), "RowExclusiveLock");
        Ok(())
    }

    fn storage_update_at(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        raw_tid: Option<u64>,
        old: &[Datum],
        new: &[Datum],
    ) -> Result<u64, DbError> {
        let xid = self.xid;
        let command_id = self.command_id;
        match method {
            AccessMethod::Heap => {
                let tid = match raw_tid {
                    Some(raw) => Tid::new((raw >> 16) as u32, (raw & 0xffff) as u16),
                    None => self.find_heap_tid_in(oid, old, true)?,
                };
                let old_tid = encode_heap_tid(tid);
                let new_tid = {
                    let table =
                        ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                    let TableStorage::Heap(table) = table else {
                        return Err(wrong_storage());
                    };
                    table
                        .update(tid, xid, command_id, new)
                        .map_err(heap_error)?
                };
                let new_tid = encode_heap_tid(new_tid);
                self.index_remove(oid, old, old_tid)?;
                self.index_add(oid, new, new_tid, xid)?;
                self.dirty.insert(oid.value());
                self.stats.record_modification(oid.value(), 0, 1, 0);
                self.stats
                    .acquire_relation_lock(self.backend_pid, oid.value(), "RowExclusiveLock");
                Ok(new_tid)
            }
            AccessMethod::Columnar => {
                let row_id = match raw_tid {
                    Some(raw) => RowId {
                        part: raw >> 32,
                        row: raw as u32,
                    },
                    None => self.find_columnar_row_id_in(oid, old, true)?,
                };
                let old_tid = encode_row_id(row_id);
                {
                    let table =
                        ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                    let TableStorage::Columnar(table) = table else {
                        return Err(wrong_storage());
                    };
                    table
                        .delete_mvcc(xid, command_id, &[row_id])
                        .map_err(columnar_error)?;
                    let rows = [new.to_vec()];
                    table
                        .insert_mvcc(xid, command_id, &rows)
                        .map_err(columnar_error)?;
                }
                let new_tid = encode_row_id(self.flush_and_locate_columnar(oid, new)?);
                self.index_remove(oid, old, old_tid)?;
                self.index_add(oid, new, new_tid, xid)?;
                self.dirty.insert(oid.value());
                self.stats.record_modification(oid.value(), 0, 1, 0);
                self.stats
                    .acquire_relation_lock(self.backend_pid, oid.value(), "RowExclusiveLock");
                Ok(new_tid)
            }
        }
    }

    fn storage_delete_at(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        raw_tid: Option<u64>,
        row: &[Datum],
    ) -> Result<u64, DbError> {
        let xid = self.xid;
        let command_id = self.command_id;
        let raw_tid = match method {
            AccessMethod::Heap => {
                let tid = match raw_tid {
                    Some(raw) => Tid::new((raw >> 16) as u32, (raw & 0xffff) as u16),
                    None => self.find_heap_tid_in(oid, row, true)?,
                };
                let table =
                    ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Heap(table) = table else {
                    return Err(wrong_storage());
                };
                table.delete(tid, xid, command_id).map_err(heap_error)?;
                encode_heap_tid(tid)
            }
            AccessMethod::Columnar => {
                let row_id = match raw_tid {
                    Some(raw) => RowId {
                        part: raw >> 32,
                        row: raw as u32,
                    },
                    None => self.find_columnar_row_id_in(oid, row, true)?,
                };
                let table =
                    ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Columnar(table) = table else {
                    return Err(wrong_storage());
                };
                table
                    .delete_mvcc(xid, command_id, &[row_id])
                    .map_err(columnar_error)?;
                encode_row_id(row_id)
            }
        };
        self.index_remove(oid, row, raw_tid)?;
        self.dirty.insert(oid.value());
        self.stats.record_modification(oid.value(), 0, 0, 1);
        self.stats
            .acquire_relation_lock(self.backend_pid, oid.value(), "RowExclusiveLock");
        Ok(raw_tid)
    }

    fn compute_generated_columns(
        &self,
        oid: Oid,
        row: &mut [Datum],
    ) -> Result<(), DbError> {
        let Some(defs) = self.generated_columns.get(&oid.value()) else {
            return Ok(());
        };
        if defs.is_empty() {
            return Ok(());
        }
        let names = self
            .relation_runtime
            .get(&oid.value())
            .map(|runtime| runtime.names.as_slice())
            .unwrap_or(&[]);
        evaluate_generated_columns(defs, names, row)
    }

    fn apply_insert_row(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        row: &[Datum],
    ) -> Result<Vec<Datum>, DbError> {
        let mut row = row.to_vec();
        self.compute_generated_columns(oid, &mut row)?;
        self.check_rls_with_check(oid, &row, RlsCommand::Insert)?;
        self.check_row_constraints(oid, &row)?;
        self.check_unique(oid, &row, None)?;
        self.check_row_foreign_keys(oid, &row)?;
        self.storage_insert(oid, method, &row)?;
        Ok(row)
    }

    fn apply_update_at(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        raw_tid: Option<u64>,
        old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, DbError> {
        let mut new = new;
        self.compute_generated_columns(oid, &mut new)?;
        self.check_rls_with_check(oid, &new, RlsCommand::Update)?;
        self.check_row_constraints(oid, &new)?;
        self.check_unique(oid, &new, raw_tid)?;
        self.check_row_foreign_keys(oid, &new)?;
        self.check_parent_update_restrict(oid, old, &new)?;
        self.storage_update_at(oid, method, raw_tid, old, &new)?;
        self.run_parent_update_actions(oid, old, &new)?;
        Ok(new)
    }

    fn apply_delete_at(
        &mut self,
        oid: Oid,
        method: AccessMethod,
        raw_tid: Option<u64>,
        row: &[Datum],
    ) -> Result<(), DbError> {
        self.check_parent_delete_restrict(oid, row)?;
        self.storage_delete_at(oid, method, raw_tid, row)?;
        self.run_parent_delete_actions(oid, row)
    }

    fn insert_row(&mut self, method: AccessMethod, row: &[Datum]) -> Result<Vec<Datum>, DbError> {
        let oid = self.sink_oid;
        let stored = self.apply_insert_row(oid, method, row)?;
        self.inserted += 1;
        Ok(stored)
    }

    fn update_row(
        &mut self,
        method: AccessMethod,
        old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, DbError> {
        let oid = self.sink_oid;
        let raw_tid = match method {
            AccessMethod::Heap => encode_heap_tid(self.find_heap_tid_in(oid, old, true)?),
            AccessMethod::Columnar => encode_row_id(self.find_columnar_row_id_in(oid, old, true)?),
        };
        let stored = self.apply_update_at(oid, method, Some(raw_tid), old, new)?;
        self.updated += 1;
        Ok(stored)
    }

    fn delete_row(&mut self, method: AccessMethod, row: &[Datum]) -> Result<(), DbError> {
        let oid = self.sink_oid;
        let raw_tid = match method {
            AccessMethod::Heap => encode_heap_tid(self.find_heap_tid_in(oid, row, true)?),
            AccessMethod::Columnar => encode_row_id(self.find_columnar_row_id_in(oid, row, true)?),
        };
        self.apply_delete_at(oid, method, Some(raw_tid), row)?;
        self.deleted += 1;
        Ok(())
    }

    fn check_row_constraints(&self, relation: Oid, values: &[Datum]) -> Result<(), DbError> {
        if let Some(checks) = self.check_constraints.get(&relation.value()) {
            for check in checks {
                check.validate(values)?;
            }
        }
        if let Some(domains) = self.domain_constraints.get(&relation.value()) {
            for domain in domains {
                domain.validate(values)?;
            }
        }
        Ok(())
    }

    fn check_unique(
        &self,
        relation: Oid,
        values: &[Datum],
        exclude: Option<u64>,
    ) -> Result<(), DbError> {
        for index in self.indexes.values() {
            if index.entry.relation != relation || !index.entry.unique {
                continue;
            }
            if !index_row_matches(index, values)? {
                continue;
            }
            let key = index_key(index, values)?;
            for row in &index.rows {
                if Some(row.tid) == exclude {
                    continue;
                }
                if row.key == key && self.clog.get_status(row.xmin) != TransactionStatus::Aborted {
                    return Err(unique_violation(&index.entry.name));
                }
            }
        }
        Ok(())
    }

    fn index_add(
        &mut self,
        relation: Oid,
        values: &[Datum],
        tid: u64,
        xmin: TransactionId,
    ) -> Result<(), DbError> {
        for index in self.indexes.values_mut() {
            if index.entry.relation == relation {
                if !index_row_matches(index, values)? {
                    continue;
                }
                let key = index_key(index, values)?;
                index.insert(key, tid, xmin)?;
            }
        }
        Ok(())
    }

    fn index_remove(&mut self, relation: Oid, values: &[Datum], tid: u64) -> Result<(), DbError> {
        for index in self.indexes.values_mut() {
            if index.entry.relation == relation {
                if !index_row_matches(index, values)? {
                    continue;
                }
                let key = index_key(index, values)?;
                index.delete(&key, tid)?;
            }
        }
        Ok(())
    }

    /// Flushes the columnar row store and returns the now-stable identifier of
    /// `row`.
    fn flush_and_locate_columnar(&mut self, oid: Oid, row: &[Datum]) -> Result<RowId, DbError> {
        {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                oid,
                AccessMethod::Columnar,
            )?;
            let TableStorage::Columnar(table) = table else {
                return Err(wrong_storage());
            };
            table.flush().map_err(columnar_error)?;
        }
        let mut snapshot = self.snapshot.clone();
        snapshot.set_curcid(CommandId::from_u32(
            self.command_id.as_u32().saturating_add(1),
        ));
        let candidates: Vec<(Vec<Datum>, RowId)> = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                oid,
                AccessMethod::Columnar,
            )?;
            let TableStorage::Columnar(table) = table else {
                return Err(wrong_storage());
            };
            let request = ScanRequest::all(table.column_count());
            let context = MvccScan::new(&snapshot, &self.clog, self.xid);
            let mut scan = table
                .scan_mvcc(&request, &context)
                .map_err(columnar_error)?;
            let mut rows = Vec::new();
            while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                rows.extend(batch.rows.into_iter().zip(batch.row_ids));
            }
            rows
        };
        let found = candidates
            .into_iter()
            .find(|(candidate, id)| {
                candidate == row && !self.consumed_row_ids.contains(&(oid.value(), *id))
            })
            .map(|(_, id)| id);
        match found {
            Some(id) => {
                self.consumed_row_ids.insert((oid.value(), id));
                Ok(id)
            }
            None => Err(missing_row()),
        }
    }

    /// Finds the heap tuple a modification refers to, skipping rows already
    /// consumed by the same statement.
    fn find_heap_tid_in(
        &mut self,
        relation_oid: Oid,
        row: &[Datum],
        consume: bool,
    ) -> Result<Tid, DbError> {
        let tuples = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                relation_oid,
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
            .find(|tuple| {
                tuple.values == row
                    && (!consume || !self.consumed.contains(&(relation_oid.value(), tuple.tid)))
            })
            .map(|tuple| {
                if consume {
                    self.consumed.insert((relation_oid.value(), tuple.tid));
                }
                tuple.tid
            })
            .ok_or_else(missing_row)
    }

    /// Finds the columnar row identifier for a visible row.
    fn find_columnar_row_id_in(
        &mut self,
        relation_oid: Oid,
        row: &[Datum],
        consume: bool,
    ) -> Result<RowId, DbError> {
        let found = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                relation_oid,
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
                    if candidate == row
                        && (!consume
                            || !self.consumed_row_ids.contains(&(relation_oid.value(), *id)))
                    {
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
                if consume {
                    self.consumed_row_ids.insert((relation_oid.value(), id));
                }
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
    mapping: Vec<Option<usize>>,
    defaults: Vec<Option<Datum>>,
    method: AccessMethod,
    command: RlsCommand,
}

impl TableProvider for HeapProvider {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError> {
        let mut store = self.store.borrow_mut();
        let scanned = store
            .scan_rows_with_tids(
                self.oid,
                self.method,
                self.schema.len(),
                batch_size,
                self.command,
            )
            .map_err(exec_from_db)?;
        let rows = scanned
            .iter()
            .map(|(row, _)| project_row(row.clone(), &self.schema, &self.mapping, &self.defaults))
            .collect::<Vec<_>>();
        let tids = scanned.into_iter().map(|(_, tid)| tid).collect();
        Ok(Box::new(HeapCursor {
            rows,
            tids,
            types: self.schema.iter().map(|column| column.type_oid).collect(),
            position: 0,
            batch_size: batch_size.max(1),
        }))
    }

    fn fetch(&self, tids: &[ExecTid]) -> Result<Vec<Option<Vec<Datum>>>, ExecError> {
        let mut store = self.store.borrow_mut();
        let rows = store
            .scan_rows_with_tids(
                self.oid,
                self.method,
                self.schema.len(),
                1024,
                self.command,
            )
            .map_err(exec_from_db)?;
        let by_tid: BTreeMap<u64, Vec<Datum>> =
            rows.into_iter().map(|(row, tid)| (tid, row)).collect();
        Ok(tids
            .iter()
            .map(|tid| {
                by_tid
                    .get(&tid.raw())
                    .cloned()
                    .map(|row| project_row(row, &self.schema, &self.mapping, &self.defaults))
            })
            .collect())
    }
}

/// A [`TableCursor`] over materialized relation rows.
struct HeapCursor {
    rows: Vec<Vec<Datum>>,
    tids: Vec<u64>,
    types: Vec<u32>,
    position: usize,
    batch_size: usize,
}

impl TableCursor for HeapCursor {
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
        Ok(self.next_batch_with_tids()?.map(|(batch, _)| batch))
    }

    fn next_batch_with_tids(&mut self) -> Result<Option<(Batch, Vec<ExecTid>)>, ExecError> {
        if self.position >= self.rows.len() {
            return Ok(None);
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(self.rows.len());
        let batch = Batch::from_rows(&self.rows[self.position..end], &self.types)?;
        let tids = self.tids[self.position..end]
            .iter()
            .map(|raw| ExecTid::new(*raw))
            .collect();
        self.position = end;
        Ok(Some((batch, tids)))
    }
}

/// A [`TableSink`] that writes through the selected access method using the
/// statement's MVCC identity.
struct HeapSink {
    store: Rc<RefCell<HeapStore>>,
    schema: Vec<PlanColumn>,
    method: AccessMethod,
}

/// One row modification produced by a DML plan, captured before triggers run.
#[derive(Clone, Debug)]
enum CapturedOp {
    Insert {
        row: Vec<Datum>,
    },
    Update {
        tid: Option<u64>,
        old: Vec<Datum>,
        new: Vec<Datum>,
    },
    Delete {
        tid: Option<u64>,
        old: Vec<Datum>,
    },
}

/// A row modification to apply after BEFORE triggers have approved it.
enum AppliedRow {
    Insert(Vec<Datum>),
    Update {
        tid: Option<u64>,
        old: Vec<Datum>,
        new: Vec<Datum>,
    },
    Delete { tid: Option<u64>, old: Vec<Datum> },
}

/// Maximum nesting depth of trigger invocations.
const MAX_TRIGGER_DEPTH: usize = 64;

/// Row modifications captured from a DML plan.
#[derive(Default)]
struct CaptureLog {
    ops: Vec<CapturedOp>,
}

/// A [`TableSink`] that records modifications instead of applying them.
struct CaptureSink {
    schema: Vec<PlanColumn>,
    log: Rc<RefCell<CaptureLog>>,
}

impl TableSink for CaptureSink {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn insert(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<Vec<Datum>>, ExecError> {
        let mut log = self.log.borrow_mut();
        for row in rows {
            log.ops.push(CapturedOp::Insert { row: row.clone() });
        }
        Ok(rows.to_vec())
    }

    fn update(&mut self, old: &[Datum], new: Vec<Datum>) -> Result<Vec<Datum>, ExecError> {
        self.log.borrow_mut().ops.push(CapturedOp::Update {
            tid: None,
            old: old.to_vec(),
            new: new.clone(),
        });
        Ok(new)
    }

    fn delete(&mut self, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        self.log.borrow_mut().ops.push(CapturedOp::Delete {
            tid: None,
            old: row.to_vec(),
        });
        Ok(row.to_vec())
    }

    fn update_at(
        &mut self,
        tid: ExecTid,
        old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, ExecError> {
        self.log.borrow_mut().ops.push(CapturedOp::Update {
            tid: Some(tid.raw()),
            old: old.to_vec(),
            new: new.clone(),
        });
        Ok(new)
    }

    fn delete_at(&mut self, tid: ExecTid, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        self.log.borrow_mut().ops.push(CapturedOp::Delete {
            tid: Some(tid.raw()),
            old: row.to_vec(),
        });
        Ok(row.to_vec())
    }
}

/// A [`IndexProvider`] backed by a server index.
struct ServerIndexProvider {
    store: Rc<RefCell<HeapStore>>,
    oid: Oid,
}

impl IndexProvider for ServerIndexProvider {
    fn index_scan(
        &mut self,
        _index_id: u32,
        range: KeyRange,
        snapshot: &Snapshot,
    ) -> Result<Vec<ExecTid>, ExecError> {
        let store = self.store.borrow();
        let index = store
            .indexes
            .get(&self.oid.value())
            .ok_or_else(|| ExecError::Plan(format!("index {} is not open", self.oid.value())))?;
        let registry = Registry::bootstrap();
        let table_oid = index.entry.relation.value();
        let mut tids = Vec::new();
        for row in &index.rows {
            if row.xmin != store.xid && snapshot.xid_in_progress(row.xmin) {
                continue;
            }
            if store.clog.get_status(row.xmin) == TransactionStatus::Aborted {
                continue;
            }
            if key_range_matches(&range, &row.key, &registry)? {
                tids.push(ExecTid::new(row.tid));
            }
        }
        store
            .stats
            .record_index_scan(self.oid.value(), table_oid, tids.len() as u64);
        store
            .stats
            .acquire_relation_lock(store.backend_pid, table_oid, "AccessShareLock");
        Ok(tids)
    }

    fn index_only_fetch(&mut self, _tid: ExecTid) -> Result<Option<Batch>, ExecError> {
        Ok(None)
    }

    fn bitmap_scan(
        &mut self,
        index_id: u32,
        range: KeyRange,
        snapshot: &Snapshot,
    ) -> Result<TidBitmap, ExecError> {
        let mut bitmap = TidBitmap::new();
        for tid in self.index_scan(index_id, range, snapshot)? {
            bitmap.insert(tid);
        }
        Ok(bitmap)
    }
}

fn compare_values(
    registry: &Registry,
    left: &Datum,
    right: &Datum,
) -> Result<std::cmp::Ordering, ExecError> {
    use std::cmp::Ordering;

    let less = registry
        .call("lt", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?;
    if matches!(less, Datum::Bool(true)) {
        return Ok(Ordering::Less);
    }
    let greater = registry
        .call("gt", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?;
    if matches!(greater, Datum::Bool(true)) {
        return Ok(Ordering::Greater);
    }
    Ok(Ordering::Equal)
}

fn key_range_matches(
    range: &KeyRange,
    key: &[Datum],
    registry: &Registry,
) -> Result<bool, ExecError> {
    use std::cmp::Ordering;

    let value = key.first().unwrap_or(&Datum::Null);
    if value.is_null() {
        return Ok(range.lower.is_none() && range.upper.is_none() && range.equal.is_none());
    }
    if let Some(values) = &range.equal {
        if values.is_empty() {
            return Ok(false);
        }
        let mut found = false;
        for candidate in values {
            if !candidate.is_null()
                && compare_values(registry, value, candidate)? == Ordering::Equal
            {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    if let Some(lower) = &range.lower {
        let ordering = compare_values(registry, value, &lower.value)?;
        if ordering == Ordering::Less || (ordering == Ordering::Equal && !lower.inclusive) {
            return Ok(false);
        }
    }
    if let Some(upper) = &range.upper {
        let ordering = compare_values(registry, value, &upper.value)?;
        if ordering == Ordering::Greater || (ordering == Ordering::Equal && !upper.inclusive) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl TableSink for HeapSink {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn insert(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<Vec<Datum>>, ExecError> {
        let mut store = self.store.borrow_mut();
        let mut stored = Vec::with_capacity(rows.len());
        for row in rows {
            stored.push(
                store
                    .insert_row(self.method, row)
                    .map_err(exec_from_db)?,
            );
        }
        Ok(stored)
    }

    fn update(&mut self, old: &[Datum], new: Vec<Datum>) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        store
            .update_row(self.method, old, new)
            .map_err(exec_from_db)
    }

    fn delete(&mut self, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        store.delete_row(self.method, row).map_err(exec_from_db)?;
        Ok(row.to_vec())
    }

    fn update_at(
        &mut self,
        tid: ExecTid,
        old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, ExecError> {
        if self.method != AccessMethod::Heap {
            return self.update(old, new);
        }
        let mut store = self.store.borrow_mut();
        let oid = store.sink_oid;
        let stored = store
            .apply_update_at(oid, self.method, Some(tid.raw()), old, new)
            .map_err(exec_from_db)?;
        store.updated += 1;
        Ok(stored)
    }

    fn delete_at(&mut self, tid: ExecTid, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        if self.method != AccessMethod::Heap {
            return self.delete(row);
        }
        let mut store = self.store.borrow_mut();
        let oid = store.sink_oid;
        store
            .apply_delete_at(oid, self.method, Some(tid.raw()), row)
            .map_err(exec_from_db)?;
        store.deleted += 1;
        Ok(row.to_vec())
    }
}

#[derive(Debug, Clone)]
struct ExplainRuntimeOptions {
    analyze: bool,
    verbose: bool,
    costs: bool,
    buffers: bool,
    timing: bool,
    format: String,
}

fn explain_options(stmt: &rusty_sql::ast::ExplainStmt) -> Result<ExplainRuntimeOptions, DbError> {
    let mut options = ExplainRuntimeOptions {
        analyze: stmt.analyze,
        verbose: stmt.verbose,
        costs: true,
        buffers: false,
        timing: true,
        format: "TEXT".to_owned(),
    };
    for option in &stmt.options {
        let name = option.name.to_ascii_uppercase();
        let value = option
            .value
            .as_deref()
            .map(|v| v.trim_matches('"').trim_matches('\'').to_ascii_uppercase());
        match name.as_str() {
            "ANALYZE" => {
                options.analyze = parse_bool_option(&name, value.as_deref(), true)?;
            }
            "VERBOSE" => {
                options.verbose = parse_bool_option(&name, value.as_deref(), true)?;
            }
            "COSTS" => {
                options.costs = parse_bool_option(&name, value.as_deref(), true)?;
            }
            "BUFFERS" => {
                options.buffers = parse_bool_option(&name, value.as_deref(), true)?;
            }
            "TIMING" => {
                options.timing = parse_bool_option(&name, value.as_deref(), true)?;
            }
            "FORMAT" => {
                let format = value.unwrap_or_else(|| "TEXT".to_owned());
                if format != "TEXT" && format != "JSON" {
                    return Err(DbError::feature_not_supported(&format!(
                        "EXPLAIN FORMAT {format}"
                    )));
                }
                options.format = format;
            }
            _ => {
                return Err(DbError::feature_not_supported(&format!(
                    "EXPLAIN option {name}"
                )));
            }
        }
    }
    // FORMAT TEXT and FORMAT JSON are supported.
    if options.format != "TEXT" && options.format != "JSON" {
        return Err(DbError::feature_not_supported(&format!(
            "EXPLAIN FORMAT {}",
            options.format
        )));
    }
    Ok(options)
}

fn parse_bool_option(name: &str, value: Option<&str>, default: bool) -> Result<bool, DbError> {
    let Some(value) = value else {
        return Ok(default);
    };
    match value {
        "TRUE" | "ON" | "1" => Ok(true),
        "FALSE" | "OFF" | "0" => Ok(false),
        _ => Err(DbError::new(
            sqlstate::INVALID_PARAMETER_VALUE,
            format!("invalid value for EXPLAIN option \"{name}\": \"{value}\""),
        )),
    }
}

fn annotate_explain_actuals(text: &str, total_ms: f64, rows: usize) -> String {
    let mut out = String::new();
    let mut first = true;
    for line in text.lines() {
        if first && line.contains("(cost=") {
            // Insert actuals before the final closing paren of the cost block.
            if let Some(pos) = line.rfind(')') {
                let (before, _after) = line.split_at(pos);
                out.push_str(before);
                out.push_str(&format!(
                    " actual time={total_ms:.3}..{total_ms:.3} rows={rows} loops=1)"
                ));
                out.push('\n');
                first = false;
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    // If we didn't find a cost line (e.g. utility plan), append a summary line.
    if first {
        out.push_str(&format!(
            "Actual time: {total_ms:.3}..{total_ms:.3} rows={rows} loops=1\n"
        ));
    }
    out
}

fn parse_command_rows(tag: &str) -> usize {
    // INSERT oid rows, UPDATE rows, DELETE rows, MERGE rows, SELECT rows
    let parts: Vec<&str> = tag.split_whitespace().collect();
    match parts.as_slice() {
        ["INSERT", _oid, n] => n.parse().unwrap_or(0),
        ["UPDATE", n] | ["DELETE", n] | ["MERGE", n] | ["SELECT", n] => n.parse().unwrap_or(0),
        _ => 0,
    }
}


impl EngineInner {
    /// Runs one statement for a session, opening and closing an implicit
    /// transaction when needed.
    fn run_context(
        &mut self,
        mut context: TxnContext,
        mut statement: Statement,
        params: Vec<rusty_types::Datum>,
        batch_size: usize,
        access_method: &str,
    ) -> (TxnContext, Result<QueryResult, DbError>) {
        self.current_xid = context.xid.unwrap_or(TransactionId::INVALID);
        match &statement {
            Statement::PrepareTransaction(stmt) => {
                let result = self.prepare_transaction(&mut context, &stmt.gid);
                self.current_xid = TransactionId::INVALID;
                return (context, result);
            }
            Statement::CommitPrepared(stmt) => {
                let result = self.commit_prepared(&context, &stmt.gid);
                self.current_xid = TransactionId::INVALID;
                return (context, result);
            }
            Statement::RollbackPrepared(stmt) => {
                let result = self.rollback_prepared(&context, &stmt.gid);
                self.current_xid = TransactionId::INVALID;
                return (context, result);
            }
            _ => {}
        }
        if let Err(error) = crate::user_functions::expand_statement(
            &self.ddl.functions,
            &self.catalog,
            &mut statement,
            None,
        ) {
            if !context.explicit {
                context.clear();
            }
            self.current_xid = TransactionId::INVALID;
            return (context, Err(error));
        }
        if let Err(error) = self.check_table_privileges(&statement, &context.user) {
            if !context.explicit {
                context.clear();
            }
            self.current_xid = TransactionId::INVALID;
            return (context, Err(error));
        }
        let write = is_write(&statement);
        let (implicit, command_id, snapshot) = match self.begin_statement(&mut context, write) {
            Ok(prepared) => prepared,
            Err(error) => {
                if !context.explicit {
                    context.clear();
                }
                self.current_xid = TransactionId::INVALID;
                return (context, Err(error));
            }
        };
        self.current_xid = context.xid.unwrap_or(TransactionId::INVALID);
        if let Err(error) = self.acquire_statement_locks(&statement, &mut context) {
            // A pending lock wait leaves the transaction open so the session
            // can wait and retry the statement; any other error ends it.
            if error.wait.is_none() {
                self.end_statement(&mut context, implicit, false);
            }
            self.current_xid = TransactionId::INVALID;
            return (context, Err(error));
        }
        let current_xid = context.xid.unwrap_or(TransactionId::INVALID);
        self.current_xid = current_xid;

        let result = self.run(
            &statement,
            &params,
            &snapshot,
            current_xid,
            command_id,
            batch_size.max(1),
            access_method,
            context.backend_pid,
            &context.user,
            &context.database,
            &mut context.command_id,
        );
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.code == "40P01")
        {
            self.stats.record_deadlock();
        }

        self.end_statement(&mut context, implicit, result.is_ok());
        self.current_xid = TransactionId::INVALID;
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
            let isolation = context.isolation;
            context.begin(false, isolation);
        }
        if write && context.xid.is_none() {
            context.xid = Some(self.assign_xid()?);
        }
        context.command_id = context.command_id.saturating_add(1);
        let command_id = CommandId::from_u32(context.command_id);
        let snapshot = match (
            &context.snapshot,
            context.isolation.uses_transaction_snapshot(),
        ) {
            (Some(snapshot), true) => {
                let mut snapshot = snapshot.clone();
                snapshot.set_curcid(command_id);
                snapshot
            }
            _ => {
                let snapshot = self.snapshot(command_id);
                if context.isolation.uses_transaction_snapshot() {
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

    /// Takes the heavyweight table locks and predicate locks a statement
    /// needs, assigning a transaction id first if the statement has none.
    ///
    /// When a lock is held elsewhere the returned error carries a
    /// [`crate::error::LockWait`]; the session blocks on the lock and retries
    /// the statement. Nothing has been executed at that point, so a retry is
    /// safe.
    fn acquire_statement_locks(
        &mut self,
        statement: &Statement,
        context: &mut TxnContext,
    ) -> Result<(), DbError> {
        let mode = statement_lock_mode(statement);
        let (reads, writes) = self.statement_relations(statement)?;
        if mode.is_none() && reads.is_empty() && writes.is_empty() {
            return Ok(());
        }
        if context.xid.is_none() {
            context.xid = Some(self.assign_xid()?);
        }
        let xid = context.xid.expect("assigned above");
        let owner = LockOwner::transaction(context.backend_pid, xid.as_u32());
        let level = context.level();
        if let Some(mode) = mode {
            for relation in reads.iter().chain(writes.iter()) {
                let request = LockRequest::new(
                    owner,
                    LockTag::relation(DATABASE_OID, relation.value()),
                    mode,
                )
                .with_level(level);
                match self
                    .transactions
                    .locks
                    .acquire(request, WaitPolicy::NoWait, None, None)
                {
                    Ok(()) => {
                        let entry = context.table_locks.entry(relation.value()).or_insert(mode);
                        if mode > *entry {
                            *entry = mode;
                        }
                    }
                    Err(rusty_txn::TxnError::LockNotAvailable { .. }) => {
                        return Err(DbError::lock_wait(request));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if context.isolation.uses_ssi() {
            let mut ssi = self
                .transactions
                .ssi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ssi.begin(xid, true);
            for relation in &reads {
                ssi.read_relation(xid, relation.value())?;
            }
            for relation in &writes {
                ssi.write_relation(xid, relation.value())?;
            }
        }
        Ok(())
    }

    /// Checks the table privileges `statement` needs for `user`.
    fn check_table_privileges(
        &self,
        statement: &Statement,
        user: &str,
    ) -> Result<(), DbError> {
        let Ok(role) = self.catalog.role(user) else {
            return Ok(());
        };
        let role_oid = role.oid;
        if self.catalog.is_superuser(role_oid) {
            return Ok(());
        }
        let mut checks = Vec::new();
        collect_statement_privileges(statement, &mut checks);
        for (name, privilege) in checks {
            let Ok(relation) = self.resolve_relation(&name) else {
                continue;
            };
            if relation.is_system() || is_virtual_relation(relation.oid) {
                continue;
            }
            let relation_oid = relation.oid;
            let relation_name = relation.name.clone();
            let allowed = self
                .catalog
                .has_privilege(
                    role_oid,
                    ObjectAddress::new(PG_CLASS_RELATION, relation_oid),
                    privilege,
                )
                .unwrap_or(false);
            if !allowed {
                return Err(DbError::new(
                    "42501",
                    format!("permission denied for table {relation_name}"),
                ));
            }
        }
        Ok(())
    }

    /// Returns the relations a statement reads and writes.
    fn statement_relations(&self, statement: &Statement) -> Result<(Vec<Oid>, Vec<Oid>), DbError> {
        let mut read_names = Vec::new();
        let mut write_names = Vec::new();
        match statement {
            Statement::Select(select) => collect_select_relations(select, &mut read_names),
            Statement::Insert(insert) => {
                write_names.push(insert.table.clone());
                read_names.push(insert.table.clone());
                if let InsertSource::Select(select) = &insert.source {
                    collect_select_relations(select, &mut read_names);
                }
            }
            Statement::Update(update) => {
                write_names.push(update.table.clone());
                read_names.push(update.table.clone());
                collect_from_items(&update.from, &mut read_names);
            }
            Statement::Delete(delete) => {
                write_names.push(delete.table.clone());
                read_names.push(delete.table.clone());
                collect_from_items(&delete.using, &mut read_names);
            }
            Statement::CreateIndex(create) => read_names.push(create.table.clone()),
            Statement::Drop(drop) => {
                for object in &drop.names {
                    read_names.push(object.clone());
                }
            }
            Statement::AlterTable(alter) => read_names.push(alter.table.clone()),
            Statement::Truncate(truncate) => read_names.extend(truncate.tables.iter().cloned()),
            Statement::Lock(lock) => read_names.extend(lock.tables.iter().cloned()),
            Statement::RefreshMaterializedView(stmt) => {
                write_names.push(stmt.name.clone());
                read_names.push(stmt.name.clone());
            }
            Statement::Vacuum(vacuum) => {
                for relation in &vacuum.tables {
                    read_names.push(relation.table.clone());
                }
            }
            Statement::Analyze(analyze) => {
                for relation in &analyze.tables {
                    read_names.push(relation.table.clone());
                }
            }
            Statement::Cluster(cluster) => {
                if let Some(table) = &cluster.table {
                    read_names.push(table.clone());
                }
            }
            Statement::Reindex(reindex) => {
                if let Some(name) = &reindex.name {
                    match reindex.target {
                        Some(rusty_sql::ast::ReindexTarget::Table)
                        | Some(rusty_sql::ast::ReindexTarget::Index)
                        | None => read_names.push(name.clone()),
                        Some(rusty_sql::ast::ReindexTarget::Schema)
                        | Some(rusty_sql::ast::ReindexTarget::Database)
                        | Some(rusty_sql::ast::ReindexTarget::System) => {}
                    }
                }
            }
            Statement::Copy(copy) => {
                if let Some(table) = &copy.table {
                    read_names.push(table.clone());
                }
                if let Some(query) = &copy.query {
                    collect_select_relations(query, &mut read_names);
                }
            }
            _ => {}
        }
        if let Some(with) = statement_with_clause(statement) {
            for cte in &with.ctes {
                if is_data_modifying_statement(&cte.query) {
                    collect_statement_relations_impl(&cte.query, &mut read_names, true);
                    collect_dml_target_relations(&cte.query, &mut read_names);
                    collect_dml_target_relations(&cte.query, &mut write_names);
                }
            }
        }
        let resolve = |names: Vec<ObjectName>| -> Result<Vec<Oid>, DbError> {
            let mut oids: Vec<Oid> = Vec::new();
            for name in names {
                if let Ok(relation) = self.resolve_relation(&name)
                    && !oids.contains(&relation.oid)
                {
                    oids.push(relation.oid);
                }
            }
            Ok(oids)
        };
        Ok((resolve(read_names)?, resolve(write_names)?))
    }

    /// Re-acquires the table locks of prepared transactions and keeps their
    /// transaction ids in the active set so snapshots treat them as running.
    fn recover_prepared(&mut self) -> Result<(), DbError> {
        for entry in self.transactions.prepared.recover() {
            let xid = TransactionId::from_u32(entry.xid);
            if xid.is_normal() {
                self.active.insert(entry.xid);
                if !xid.is_older_than(self.next_xid) {
                    self.next_xid = xid.next();
                }
            }
            let owner = LockOwner::transaction(0, entry.xid);
            for (relation, mode) in &entry.relations {
                self.transactions
                    .locks
                    .acquire(
                        LockRequest::new(owner, LockTag::relation(DATABASE_OID, *relation), *mode),
                        WaitPolicy::Block,
                        None,
                        None,
                    )
                    .map_err(txn_error)?;
            }
        }
        Ok(())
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

    /// Executes `PREPARE TRANSACTION 'gid'`.
    fn prepare_transaction(
        &mut self,
        context: &mut TxnContext,
        gid: &str,
    ) -> Result<QueryResult, DbError> {
        if !context.explicit {
            return Err(DbError::new(
                "25P01",
                "PREPARE TRANSACTION can only be used in transaction blocks",
            ));
        }
        let xid = match context.xid {
            Some(xid) => xid,
            None => {
                let xid = self.assign_xid()?;
                context.xid = Some(xid);
                xid
            }
        };
        let mut entry = PreparedEntry::new(gid, xid.as_u32(), context.isolation)
            .with_owner(context.user.clone())
            .with_database(context.database.clone());
        for (relation, mode) in &context.table_locks {
            entry = entry.with_relation(*relation, *mode);
        }
        self.transactions
            .prepared
            .prepare(entry)
            .map_err(DbError::from)?;
        self.transactions.locks.transfer(
            LockOwner::transaction(context.backend_pid, xid.as_u32()),
            LockOwner::transaction(0, xid.as_u32()),
        );
        write_next_xid(&self.next_xid_path, self.next_xid)?;
        context.clear();
        Ok(QueryResult::command("PREPARE TRANSACTION"))
    }

    /// Executes `COMMIT PREPARED 'gid'`.
    fn commit_prepared(
        &mut self,
        context: &TxnContext,
        gid: &str,
    ) -> Result<QueryResult, DbError> {
        if context.explicit {
            return Err(DbError::new(
                "25P01",
                "COMMIT PREPARED cannot be run in a transaction block",
            ));
        }
        let entry = self
            .transactions
            .prepared
            .commit(gid)
            .map_err(DbError::from)?;
        let xid = TransactionId::from_u32(entry.xid);
        if entry.isolation.uses_ssi() {
            let _ = self
                .transactions
                .ssi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .commit(xid);
        }
        self.clog
            .set_status(xid, TransactionStatus::Committed)
            .map_err(mvcc_error)?;
        self.active.remove(&entry.xid);
        self.clog.checkpoint().map_err(mvcc_error)?;
        write_next_xid(&self.next_xid_path, self.next_xid)?;
        self.transactions
            .locks
            .release_owner(LockOwner::transaction(0, entry.xid));
        self.publish_pending_relations(entry.xid);
        self.temp_create_xids
            .retain(|_, created| *created != entry.xid);
        Ok(QueryResult::command("COMMIT PREPARED"))
    }

    /// Executes `ROLLBACK PREPARED 'gid'`.
    fn rollback_prepared(
        &mut self,
        context: &TxnContext,
        gid: &str,
    ) -> Result<QueryResult, DbError> {
        if context.explicit {
            return Err(DbError::new(
                "25P01",
                "ROLLBACK PREPARED cannot be run in a transaction block",
            ));
        }
        let entry = self
            .transactions
            .prepared
            .rollback(gid)
            .map_err(DbError::from)?;
        let xid = TransactionId::from_u32(entry.xid);
        self.transactions
            .ssi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort(xid);
        self.clog
            .set_status(xid, TransactionStatus::Aborted)
            .map_err(mvcc_error)?;
        self.active.remove(&entry.xid);
        self.clog.checkpoint().map_err(mvcc_error)?;
        write_next_xid(&self.next_xid_path, self.next_xid)?;
        self.transactions
            .locks
            .release_owner(LockOwner::transaction(0, entry.xid));
        self.rollback_pending_relations(entry.xid)?;
        Ok(QueryResult::command("ROLLBACK PREPARED"))
    }

    /// Drops the relations created by an uncommitted transaction that is
    /// being rolled back.
    fn rollback_pending_relations(&mut self, xid: u32) -> Result<(), DbError> {
        let oids: Vec<u32> = self
            .pending_relations
            .iter()
            .filter(|(_, creating)| **creating == xid)
            .map(|(oid, _)| *oid)
            .collect();
        if oids.is_empty() {
            return Ok(());
        }
        let fresh = self.assign_xid()?;
        let snapshot = Snapshot::new(self.next_xid, self.next_xid, Vec::new(), CommandId::MAX);
        for raw in oids {
            self.pending_relations.remove(&raw);
            self.drop_relation_oid(Oid::new(raw), &snapshot, fresh, CommandId::MAX)?;
        }
        self.clog
            .set_status(fresh, TransactionStatus::Committed)
            .map_err(mvcc_error)?;
        self.active.remove(&fresh.as_u32());
        self.clog.checkpoint().map_err(mvcc_error)?;
        write_next_xid(&self.next_xid_path, self.next_xid)?;
        Ok(())
    }

    fn commit(&mut self, context: &TxnContext) -> Result<(), DbError> {
        self.stats.release_locks(context.backend_pid);
        if let Some(xid) = context.xid {
            if context.isolation.uses_ssi() {
                let outcome = {
                    let mut ssi = self
                        .transactions
                        .ssi
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    ssi.commit(xid)
                };
                if let Err(error) = outcome {
                    self.abort(context)?;
                    return Err(error.into());
                }
            }
            self.clog
                .set_status(xid, TransactionStatus::Committed)
                .map_err(mvcc_error)?;
            self.active.remove(&xid.as_u32());
            self.clog.checkpoint().map_err(mvcc_error)?;
            write_next_xid(&self.next_xid_path, self.next_xid)?;
            self.transactions
                .locks
                .release_owner(LockOwner::transaction(context.backend_pid, xid.as_u32()));
            self.publish_pending_relations(xid.as_u32());
        }
        self.apply_on_commit_actions(context.backend_pid)?;
        if let Some(xid) = context.xid {
            self.temp_create_xids
                .retain(|_, created| *created != xid.as_u32());
        }
        Ok(())
    }

    fn abort(&mut self, context: &TxnContext) -> Result<(), DbError> {
        self.stats.release_locks(context.backend_pid);
        if let Some(xid) = context.xid {
            self.transactions
                .ssi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .abort(xid);
            self.clog
                .set_status(xid, TransactionStatus::Aborted)
                .map_err(mvcc_error)?;
            self.active.remove(&xid.as_u32());
            self.clog.checkpoint().map_err(mvcc_error)?;
            write_next_xid(&self.next_xid_path, self.next_xid)?;
            self.transactions
                .locks
                .release_owner(LockOwner::transaction(context.backend_pid, xid.as_u32()));
            self.publish_pending_relations(xid.as_u32());
        }
        self.rollback_temporary_creations(context.xid)?;
        Ok(())
    }

    /// Applies pending `ON COMMIT` actions for a session's temporary tables.
    fn apply_on_commit_actions(&mut self, session_id: i32) -> Result<(), DbError> {
        let actions: Vec<(u32, OnCommitAction)> = self
            .temporary
            .get(&session_id)
            .map(|oids| {
                oids.iter()
                    .filter_map(|oid| {
                        self.temp_on_commit
                            .get(oid)
                            .copied()
                            .map(|action| (*oid, action))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if actions.is_empty() {
            return Ok(());
        }
        let needs_xid = actions
            .iter()
            .any(|(_, action)| *action == OnCommitAction::Drop);
        let xid = if needs_xid {
            Some(self.assign_xid()?)
        } else {
            None
        };
        let snapshot = Snapshot::new(self.next_xid, self.next_xid, Vec::new(), CommandId::MAX);
        let mut ddl_changed = false;
        for (raw_oid, action) in actions {
            match action {
                OnCommitAction::PreserveRows => {
                    self.temp_on_commit.remove(&raw_oid);
                }
                OnCommitAction::DeleteRows => {
                    if self.clear_relation_data(Oid::new(raw_oid), false)? {
                        ddl_changed = true;
                    }
                }
                OnCommitAction::Drop => {
                    self.temp_on_commit.remove(&raw_oid);
                    self.temp_create_xids.remove(&raw_oid);
                    self.drop_relation_oid(
                        Oid::new(raw_oid),
                        &snapshot,
                        xid.expect("assigned for DROP"),
                        CommandId::MAX,
                    )?;
                    if let Some(oids) = self.temporary.get_mut(&session_id) {
                        oids.remove(&raw_oid);
                    }
                }
            }
        }
        if ddl_changed {
            self.persist_ddl()?;
        }
        if let Some(xid) = xid {
            self.clog
                .set_status(xid, TransactionStatus::Committed)
                .map_err(mvcc_error)?;
            self.active.remove(&xid.as_u32());
            self.clog.checkpoint().map_err(mvcc_error)?;
            write_next_xid(&self.next_xid_path, self.next_xid)?;
        }
        Ok(())
    }

    /// Removes temporary tables created by an aborted transaction, matching
    /// PostgreSQL's transactional creation of temporary tables.
    fn rollback_temporary_creations(&mut self, xid: Option<TransactionId>) -> Result<(), DbError> {
        let Some(xid) = xid else {
            return Ok(());
        };
        let created: Vec<u32> = self
            .temp_create_xids
            .iter()
            .filter(|(_, created)| **created == xid.as_u32())
            .map(|(oid, _)| *oid)
            .collect();
        if created.is_empty() {
            return Ok(());
        }
        let fresh_xid = self.assign_xid()?;
        let snapshot = Snapshot::new(self.next_xid, self.next_xid, Vec::new(), CommandId::MAX);
        for raw_oid in created {
            self.temp_create_xids.remove(&raw_oid);
            self.temp_on_commit.remove(&raw_oid);
            self.drop_relation_oid(
                Oid::new(raw_oid),
                &snapshot,
                fresh_xid,
                CommandId::MAX,
            )?;
            for oids in self.temporary.values_mut() {
                oids.remove(&raw_oid);
            }
        }
        self.clog
            .set_status(fresh_xid, TransactionStatus::Committed)
            .map_err(mvcc_error)?;
        self.active.remove(&fresh_xid.as_u32());
        self.clog.checkpoint().map_err(mvcc_error)?;
        write_next_xid(&self.next_xid_path, self.next_xid)?;
        Ok(())
    }

    /// Applies a session's `search_path` GUC and temporary namespace to the
    /// catalog, and installs the `regclass` relation resolver.
    fn apply_session_catalog(&mut self, session: &SessionContext) {
        let temp_namespace = self.temp_namespaces.get(&session.backend_pid).cloned();
        let raw = session
            .setting("search_path")
            .unwrap_or("\"$user\", public");
        let mut entries = parse_search_path_guc(raw, &session.user, temp_namespace.as_deref());
        // Keep only schemas that exist, like PostgreSQL's lookup path.
        entries.retain(|entry| self.catalog.namespace(entry).is_ok());
        let mut effective = Vec::with_capacity(entries.len() + 1);
        if let Some(namespace) = &temp_namespace {
            effective.push(namespace.clone());
        }
        for entry in &entries {
            if temp_namespace.as_deref() != Some(entry.as_str()) {
                effective.push(entry.clone());
            }
        }
        let path: Vec<&str> = effective.iter().map(String::as_str).collect();
        let _ = self.catalog.set_search_path(&path);
        self.session_search_path = entries
            .into_iter()
            .filter(|entry| temp_namespace.as_deref() != Some(entry.as_str()))
            .collect();
        let catalog = self.catalog.clone();
        rusty_funcs::set_relation_oid_resolver(Some(Arc::new(move |name: &str| {
            relation_oid_in_catalog(&catalog, name)
        })));
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        statement: &Statement,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let mut expanded = statement.clone();
        if !self.ddl.functions.is_empty() {
            let functions = self.ddl.functions.clone();
            let catalog = self.catalog.clone();
            let mut runner = EnginePlpgsqlRunner {
                inner: self,
                xid,
                command_counter,
                batch_size: batch_size.max(1),
                access_method: access_method.to_owned(),
                session_id,
                user: user.to_owned(),
                database: database.to_owned(),
            };
            crate::user_functions::expand_statement(
                &functions,
                &catalog,
                &mut expanded,
                Some(crate::user_functions::ExpandOptions {
                    params: params.to_vec(),
                    user: user.to_owned(),
                    database: database.to_owned(),
                    backend_pid: session_id,
                    plpgsql: crate::user_functions::PlpgsqlAction::Call(&mut runner),
                }),
            )?;
        }
        crate::xml_table_functions::expand_statement(
            self,
            &mut expanded,
            snapshot,
            xid,
            batch_size,
            session_id,
            database,
            user,
        )?;
        if let Statement::Select(select) = &expanded
            && let SelectBody::Simple(simple) = &select.body
            && let Some(into) = &simple.into
        {
            let mut query = select.clone();
            if let SelectBody::Simple(simple) = &mut query.body {
                simple.into = None;
            }
            let create = CreateTableAsStmt {
                name: into.table.clone(),
                if_not_exists: false,
                temporary: into.temporary,
                columns: Vec::new(),
                using: None,
                storage_parameters: Vec::new(),
                tablespace: None,
                query: Box::new(query),
                execute: None,
                on_commit: None,
                with_data: Some(true),
                span: into.span,
            };
            return self.create_table_as(
                &create,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                user,
            );
        }
        if statement_has_data_modifying_ctes(&expanded) {
            expanded = self.execute_data_modifying_ctes(
                &expanded,
                params,
                snapshot,
                xid,
                command_id,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            )?;
        }
        let statement = &expanded;
        match statement {
            Statement::CreateTable(create) => {
                self.create_table(create, access_method, xid, command_id, session_id, &user)
            }
            Statement::CreateIndex(create) => self.create_index(create, snapshot, xid, command_id),
            Statement::Drop(drop) => {
                self.drop_statement(drop, snapshot, xid, command_id, &user, &database)
            }
            Statement::AlterTable(alter) => self.alter_table(alter, snapshot, xid, command_id),
            Statement::Truncate(truncate) => self.truncate(truncate, snapshot, xid, command_id),
            Statement::Lock(lock) => self.lock_table(lock),
            Statement::Vacuum(vacuum) => self.vacuum(vacuum, snapshot, xid, command_id),
            Statement::Analyze(analyze) => self.analyze(analyze, snapshot, xid, command_id),
            Statement::Cluster(cluster) => self.cluster(cluster),
            Statement::Reindex(reindex) => self.reindex_stmt(reindex, snapshot, xid),
            Statement::Comment(comment) => self.comment(comment, snapshot, xid, command_id),
            Statement::SecurityLabel(label) => self.security_label(label, snapshot),
            Statement::CreateStatistics(_) => Ok(QueryResult::command("CREATE STATISTICS")),
            Statement::AlterStatistics(_) => Ok(QueryResult::command("ALTER STATISTICS")),
            Statement::CreateAggregate(create) => {
                self.create_aggregate(create, xid, command_id, user)
            }
            Statement::CreateCollation(_) => Ok(QueryResult::command("CREATE COLLATION")),
            Statement::AlterCollation(_) => Ok(QueryResult::command("ALTER COLLATION")),
            Statement::Select(_) => {
                self.select(statement, params, snapshot, xid, batch_size, session_id, user)
            }
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => {
                self.modify(
                    statement,
                    params,
                    snapshot,
                    xid,
                    command_id,
                    batch_size,
                    session_id,
                    access_method,
                    user,
                    database,
                    command_counter,
                )
            }
            Statement::Explain(explain) => self.explain(
                explain,
                params,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                user,
                database,
                command_counter,
            ),
            Statement::CreatePublication(create) => {
                self.create_publication(create, snapshot, xid, command_id, &user)
            }
            Statement::AlterPublication(alter) => {
                self.alter_publication(alter, snapshot, xid, command_id)
            }
            Statement::CreateSubscription(create) => {
                self.create_subscription(create, snapshot, xid, command_id, &user, &database)
            }
            Statement::AlterSubscription(alter) => {
                self.alter_subscription(alter, snapshot, xid, command_id)
            }
            Statement::CreateSchema(create) => self.create_schema(create, xid, command_id, &user),
            Statement::AlterSchema(alter) => self.alter_schema(alter, snapshot, xid, command_id),
            Statement::CreateView(create) => {
                self.create_view(create, snapshot, xid, command_id, session_id, &user)
            }
            Statement::CreateTableAs(create) => self.create_table_as(
                create,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                &user,
            ),
            Statement::CreateMaterializedView(create) => self.create_materialized_view(
                create,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                &user,
            ),
            Statement::CreateSequence(create) => {
                self.create_sequence(create, xid, command_id, &user)
            }
            Statement::AlterSequence(alter) => {
                self.alter_sequence(alter, snapshot, xid, command_id)
            }
            Statement::CreateType(create) => self.create_type(create, xid, command_id, &user),
            Statement::AlterType(alter) => self.alter_type(alter, snapshot, xid, command_id),
            Statement::CreateDomain(create) => self.create_domain(create, xid, command_id, &user),
            Statement::AlterDomain(alter) => {
                self.alter_domain(alter, snapshot, xid, command_id)
            }
            Statement::CreateFunction(create) => {
                self.create_function(create, xid, command_id, &user)
            }
            Statement::Call(call) => self.call_procedure(
                call,
                xid,
                command_id,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            ),
            Statement::CreateLanguage(create) => self.create_language(create, xid, command_id),
            Statement::CreateTablespace(create) => {
                self.create_tablespace(create, xid, command_id, &user)
            }
            Statement::AlterTablespace(alter) => {
                self.alter_tablespace(alter, snapshot, xid, command_id)
            }
            Statement::CreateCast(create) => self.create_cast(create),
            Statement::CreateTransform(create) => self.create_transform(create),
            Statement::CreateEventTrigger(create) => self.create_event_trigger(create),
            Statement::AlterEventTrigger(alter) => self.alter_event_trigger(alter),
            Statement::CreateOperator(create) => self.create_operator(create),
            Statement::CreateOperatorClass(_) => Ok(QueryResult::command("CREATE OPERATOR CLASS")),
            Statement::CreateOperatorFamily(_) => Ok(QueryResult::command("CREATE OPERATOR FAMILY")),
            Statement::CreateConversion(_) => Ok(QueryResult::command("CREATE CONVERSION")),
            Statement::CreateAccessMethod(_) => Ok(QueryResult::command("CREATE ACCESS METHOD")),
            Statement::CreateExtension(_) => Ok(QueryResult::command("CREATE EXTENSION")),
            Statement::AlterExtension(_) => Ok(QueryResult::command("ALTER EXTENSION")),
            Statement::CreateTextSearch(stmt) => Ok(QueryResult::command(match stmt.kind {
                rusty_sql::ast::TextSearchKind::Configuration => "CREATE TEXT SEARCH CONFIGURATION",
                rusty_sql::ast::TextSearchKind::Dictionary => "CREATE TEXT SEARCH DICTIONARY",
                rusty_sql::ast::TextSearchKind::Parser => "CREATE TEXT SEARCH PARSER",
                rusty_sql::ast::TextSearchKind::Template => "CREATE TEXT SEARCH TEMPLATE",
            })),
            Statement::AlterTextSearch(stmt) => Ok(QueryResult::command(match stmt.kind {
                rusty_sql::ast::TextSearchKind::Configuration => "ALTER TEXT SEARCH CONFIGURATION",
                rusty_sql::ast::TextSearchKind::Dictionary => "ALTER TEXT SEARCH DICTIONARY",
                rusty_sql::ast::TextSearchKind::Parser => "ALTER TEXT SEARCH PARSER",
                rusty_sql::ast::TextSearchKind::Template => "ALTER TEXT SEARCH TEMPLATE",
            })),
            Statement::CreateForeignDataWrapper(_) => Ok(QueryResult::command("CREATE FOREIGN DATA WRAPPER")),
            Statement::CreateServer(_) => Ok(QueryResult::command("CREATE SERVER")),
            Statement::AlterServer(_) => Ok(QueryResult::command("ALTER SERVER")),
            Statement::CreateUserMapping(_) => Ok(QueryResult::command("CREATE USER MAPPING")),
            Statement::AlterUserMapping(_) => Ok(QueryResult::command("ALTER USER MAPPING")),
            Statement::CreateForeignDataWrapper(_) => {
                Ok(QueryResult::command("CREATE FOREIGN DATA WRAPPER"))
            }
            Statement::CreateServer(_) => Ok(QueryResult::command("CREATE SERVER")),
            Statement::AlterServer(_) => Ok(QueryResult::command("ALTER SERVER")),
            Statement::CreateUserMapping(_) => Ok(QueryResult::command("CREATE USER MAPPING")),
            Statement::AlterUserMapping(_) => Ok(QueryResult::command("ALTER USER MAPPING")),
            Statement::CreateForeignTable(_) => Ok(QueryResult::command("CREATE FOREIGN TABLE")),
            Statement::ImportForeignSchema(_) => Ok(QueryResult::command("IMPORT FOREIGN SCHEMA")),
            Statement::CreateOperatorClass(_) => Ok(QueryResult::command("CREATE OPERATOR CLASS")),
            Statement::CreateOperatorFamily(_) => Ok(QueryResult::command("CREATE OPERATOR FAMILY")),
            Statement::CreateDatabase(create) => {
                self.create_database(create, xid, command_id, &user)
            }
            Statement::AlterDatabase(alter) => {
                self.alter_database(alter, snapshot, xid, command_id, &database)
            }
            Statement::CreateRole(create) => self.create_role(create, xid, command_id),
            Statement::Grant(grant) => self.grant_revoke(grant, snapshot, xid, command_id, &user),
            Statement::AlterRole(alter) => self.alter_role(alter, snapshot, xid, command_id),
            Statement::CreateTrigger(create) => self.create_trigger(create, xid, command_id, &user),
            Statement::CreatePolicy(create) => self.create_policy(create, xid, command_id),
            Statement::AlterPolicy(alter) => self.alter_policy(alter, snapshot, xid, command_id),
            Statement::Do(do_stmt) => self.execute_do(
                do_stmt,
                xid,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            ),
            Statement::RefreshMaterializedView(stmt) => self.refresh_materialized_view(
                stmt,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                user,
            ),
            Statement::Utility(utility) if utility.kind == "REFRESH" => {
                // Fallback for non-materialized refresh forms parsed as utility.
                Err(DbError::feature_not_supported("REFRESH"))
            }
            Statement::Utility(utility) if utility.kind == "CHECKPOINT" => {
                Ok(QueryResult::command("CHECKPOINT"))
            }
            Statement::Utility(utility) if utility.kind == "LOAD" => {
                Ok(QueryResult::command("LOAD"))
            }
            Statement::Load(_) => Ok(QueryResult::command("LOAD")),
            Statement::Utility(utility) if utility.kind == "DROP OWNED" => {
                self.drop_owned(&utility.text)
            }
            Statement::Utility(utility) if utility.kind == "REASSIGN OWNED" => {
                self.reassign_owned(&utility.text)
            }
            Statement::Utility(utility) => Err(DbError::feature_not_supported(&format!(
                "UTILITY {}",
                utility.kind
            ))),
            other => Err(DbError::feature_not_supported(statement_name(&other))),
        }
    }

    /// Executes a `DO` anonymous PL/pgSQL block.
    ///
    /// The block is compiled as a parameterless procedure and run through
    /// [`EngineSpi`], so its SQL statements execute on this engine's storage
    /// in the caller's transaction. Each inner statement gets its own command
    /// id (advanced on `command_counter`, which aliases the session's
    /// transaction command counter) and a fresh snapshot, matching
    /// `READ COMMITTED` statement semantics. Savepoints opened by the
    /// interpreter for `BEGIN ... EXCEPTION` blocks are no-ops here (the
    /// engine has no data savepoint rollback), and `RAISE NOTICE` output is
    /// dropped because [`QueryResult`] carries no notices.
    #[allow(clippy::too_many_arguments)]
    fn execute_do(
        &mut self,
        do_stmt: &DoStmt,
        xid: TransactionId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        if let Some(language) = &do_stmt.language
            && !language.value.eq_ignore_ascii_case("plpgsql")
        {
            return Err(DbError::feature_not_supported(&format!(
                "DO language \"{}\"",
                language.value
            )));
        }
        let mut function =
            PlpgsqlFunction::compile_procedure(&do_stmt.code, &[]).map_err(plpgsql_to_db)?;
        let mut spi = EngineSpi {
            inner: self,
            xid,
            command_counter,
            batch_size,
            access_method: access_method.to_owned(),
            session_id,
            user: user.to_owned(),
            database: database.to_owned(),
        };
        function.call(&[], &mut spi).map_err(plpgsql_to_db)?;
        Ok(QueryResult::command("DO"))
    }

    /// Routes each row of an `INSERT` into a partitioned table to the matching
    /// leaf partition and executes it there.
    #[allow(clippy::too_many_arguments)]
    fn insert_partitioned(
        &mut self,
        insert: &rusty_sql::ast::InsertStmt,
        root: &Relation,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let InsertSource::Values(rows) = &insert.source else {
            return Err(DbError::feature_not_supported(
                "INSERT into a partitioned table from a query",
            ));
        };
        let key = root.partition_key.as_ref().ok_or_else(|| {
            DbError::new("42809", format!("\"{}\" is not partitioned", root.name))
        })?;
        let target_columns: Vec<String> = if insert.columns.is_empty() {
            root.visible_attributes()
                .map(|attribute| attribute.name.clone())
                .collect()
        } else {
            insert
                .columns
                .iter()
                .map(|column| column.value.clone())
                .collect()
        };
        let mut all_rows: Vec<Vec<Datum>> = Vec::new();
        let mut fields = None;
        let mut inserted: u64 = 0;
        for row in rows {
            let mut key_values = Vec::with_capacity(key.columns.len());
            for column in &key.columns {
                let attribute = root
                    .attribute_by_number(column.attnum)
                    .map_err(catalog_error)?;
                let value = match target_columns
                    .iter()
                    .position(|candidate| *candidate == attribute.name)
                {
                    Some(index) => match row.get(index) {
                        Some(expression) => Some(constant_text(expression)?),
                        None => None,
                    },
                    None => None,
                };
                key_values.push(match value {
                    Some(text) => rusty_catalog::PartitionBoundValue::Value(text),
                    None => rusty_catalog::PartitionBoundValue::Null,
                });
            }
            let target = self.route_partition(root, &key_values)?;
            let namespace = self
                .catalog
                .namespace_by_oid(target.namespace)
                .map_err(catalog_error)?;
            let mut routed = insert.clone();
            routed.table = ObjectName {
                parts: vec![
                    rusty_sql::ast::Ident {
                        value: namespace.name.clone(),
                        quoted: false,
                        span: insert.table.span,
                    },
                    rusty_sql::ast::Ident {
                        value: target.name.clone(),
                        quoted: false,
                        span: insert.table.span,
                    },
                ],
                span: insert.table.span,
            };
            routed.source = InsertSource::Values(vec![row.clone()]);
            let result = self.modify(
                &Statement::Insert(routed),
                &[],
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                user,
                database,
                command_counter,
            )?;
            inserted += result
                .tag
                .strip_prefix("INSERT 0 ")
                .and_then(|count| count.parse::<u64>().ok())
                .unwrap_or(0);
            if fields.is_none() {
                fields = Some(result.fields);
            }
            all_rows.extend(result.rows);
        }
        let fields = fields.unwrap_or_default();
        Ok(QueryResult::new(
            fields,
            all_rows,
            format!("INSERT 0 {inserted}"),
        ))
    }

    /// Finds the leaf partition of `root` that accepts `key_values`.
    fn route_partition<'a>(
        &'a self,
        root: &'a Relation,
        key_values: &[rusty_catalog::PartitionBoundValue],
    ) -> Result<&'a Relation, DbError> {
        let mut current = root;
        for _ in 0..64 {
            let Some(key) = &current.partition_key else {
                return Ok(current);
            };
            let children = self.catalog.partitions(current.oid);
            let mut chosen: Option<&Relation> = None;
            let mut default: Option<&Relation> = None;
            for child in children {
                let Some(bound) = child.partition_bound.as_ref() else {
                    continue;
                };
                match bound {
                    rusty_catalog::PartitionBound::Default => default = Some(child),
                    _ if bound_matches(bound, key, key_values) => {
                        chosen = Some(child);
                        break;
                    }
                    _ => {}
                }
            }
            let next = match chosen.or(default) {
                Some(next) => next,
                None => {
                    let columns: Vec<String> = key
                        .columns
                        .iter()
                        .map(|column| {
                            current
                                .attribute_by_number(column.attnum)
                                .map(|attribute| attribute.name.clone())
                                .unwrap_or_else(|_| "?".to_owned())
                        })
                        .collect();
                    let rendered: Vec<String> = key_values
                        .iter()
                        .map(|value| match value {
                            rusty_catalog::PartitionBoundValue::Null => "null".to_owned(),
                            rusty_catalog::PartitionBoundValue::Value(text) => text.clone(),
                            other => other.render_display(),
                        })
                        .collect();
                    return Err(DbError::new(
                        "23514",
                        format!(
                            "no partition of relation \"{}\" found for row",
                            current.name
                        ),
                    )
                    .with_detail(format!(
                        "Partition key of the failing row contains ({}) = ({}).",
                        columns.join(", "),
                        rendered.join(", ")
                    )));
                }
            };
            current = next;
        }
        Err(DbError::new(
            sqlstate::INTERNAL_ERROR,
            "partition hierarchy is too deep",
        ))
    }

    // -- DDL ----------------------------------------------------------------

    fn create_table(
        &mut self,
        create: &CreateTableStmt,
        access_method: &str,
        xid: TransactionId,
        command_id: CommandId,
        session_id: i32,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        // An explicit `USING` clause wins over default_table_access_method.
        let requested = create
            .using
            .as_ref()
            .map_or(access_method, |method| method.value.as_str());
        let method = match requested {
            "heap" => AccessMethod::Heap,
            "rustycolumnar" | "columnar" => AccessMethod::Columnar,
            other => {
                return Err(DbError::new(
                    "42704",
                    format!("access method \"{other}\" does not exist"),
                ));
            }
        };
        if create.on_commit.is_some() && !create.temporary {
            return Err(DbError::new(
                "42P16",
                "ON COMMIT can only be used on temporary tables",
            ));
        }
        let on_commit = OnCommitAction::parse(create.on_commit.as_deref())?;
        let owner = self.owner_oid(user);
        let namespace = if create.temporary {
            let namespace_name = format!("pg_temp_{session_id}");
            let oid = match self.catalog.namespace(&namespace_name) {
                Ok(namespace) => namespace.oid,
                Err(_) => {
                    let oid = self
                        .catalog
                        .create_namespace(&namespace_name, BOOTSTRAP_SUPERUSER)
                        .map_err(catalog_error)?;
                    self.insert_system_row(
                        PG_NAMESPACE_RELATION,
                        &[
                            ("oid", Datum::Oid(oid.value())),
                            ("nspname", Datum::Text(namespace_name.clone())),
                            ("nspowner", Datum::Oid(BOOTSTRAP_SUPERUSER.value())),
                        ],
                        xid,
                        command_id,
                    )?;
                    oid
                }
            };
            self.temp_namespaces.insert(session_id, namespace_name);
            oid
        } else {
            self.resolve_namespace(&create.name)?
        };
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

        let mut parents: Vec<Oid> = Vec::new();
        for parent_name in &create.inherits {
            let parent = self.resolve_relation(parent_name)?.clone();
            if parent.relkind != RelKind::Table && parent.relkind != RelKind::PartitionedTable {
                return Err(DbError::new(
                    "42809",
                    format!("\"{}\" is not a table", parent.name),
                ));
            }
            parents.push(parent.oid);
        }
        let partition_parent = match &create.partition_of {
            Some(partition) => {
                if !parents.is_empty() {
                    return Err(DbError::new(
                        "42601",
                        "cannot use INHERITS with PARTITION OF",
                    ));
                }
                let parent = self.resolve_relation(&partition.parent)?.clone();
                if parent.partition_key.is_none() {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not partitioned", parent.name),
                    ));
                }
                Some((parent, partition))
            }
            None => None,
        };

        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let relkind = if create.partition_by.is_some() {
            RelKind::PartitionedTable
        } else {
            RelKind::Table
        };
        let mut relation =
            Relation::new(oid, &name, namespace, relkind, owner).map_err(catalog_error)?;
        relation.options = method.catalog_options();
        let mut attributes: Vec<Attribute> = Vec::new();
        let mut declared_types: Vec<(i16, u32)> = Vec::new();
        let mut generated_requests: Vec<(i16, String, Expr)> = Vec::new();
        let mut identity_requests: Vec<(i16, String, bool)> = Vec::new();
        let mut serial_requests: Vec<(i16, String)> = Vec::new();
        let mut like_generated: Vec<(i16, String)> = Vec::new();
        let mut like_index_requests: Vec<(String, bool, bool, Vec<String>)> = Vec::new();
        let mut unique_requests: Vec<(String, Vec<rusty_sql::ast::Ident>, bool)> = Vec::new();
        let mut check_requests: Vec<(Option<String>, String, String, Vec<i16>)> = Vec::new();
        let mut foreign_key_requests: Vec<(
            Option<String>,
            String,
            Vec<rusty_sql::ast::Ident>,
            rusty_sql::ast::Reference,
        )> = Vec::new();

        if let Some((parent, _)) = &partition_parent {
            if !create.columns.is_empty() {
                return Err(DbError::new("42601", "cannot add columns to a partition"));
            }
            for attribute in &parent.columns {
                attributes.push(attribute.clone());
                if let Some(declared) = self
                    .ddl
                    .declared_types
                    .get(&(parent.oid.value(), attribute.attnum))
                {
                    declared_types.push((attribute.attnum, *declared));
                }
            }
            parents.push(parent.oid);
        } else {
            for parent_oid in &parents {
                let parent = self
                    .catalog
                    .relation_by_oid(*parent_oid)
                    .map_err(catalog_error)?;
                for attribute in &parent.columns {
                    match attributes
                        .iter_mut()
                        .find(|existing| existing.name == attribute.name)
                    {
                        Some(existing) => {
                            if existing.type_oid != attribute.type_oid {
                                return Err(DbError::new(
                                    "42804",
                                    format!("column \"{}\" has a type conflict", attribute.name),
                                ));
                            }
                            existing.not_null |= attribute.not_null;
                        }
                        None => {
                            let mut copy = attribute.clone();
                            copy.attnum = next_attnum(&attributes);
                            let declared = self
                                .ddl
                                .declared_types
                                .get(&(parent.oid.value(), attribute.attnum))
                                .copied()
                                .unwrap_or(0);
                            if declared != 0 {
                                declared_types.push((copy.attnum, declared));
                            }
                            attributes.push(copy);
                        }
                    }
                }
            }
            // `LIKE source [INCLUDING ...]` copies columns from each source
            // before explicitly listed columns. The base copy includes column
            // names, types, type modifiers and NOT NULL. DEFAULTS, CONSTRAINTS
            // (CHECK), INDEXES and GENERATED are honored when requested;
            // comments, statistics, storage, compression and identity are not
            // copied (there is no engine metadata for them in LIKE).
            for like in &create.like {
                let source = self.resolve_relation(&like.source)?.clone();
                if !matches!(
                    source.relkind,
                    RelKind::Table
                        | RelKind::PartitionedTable
                        | RelKind::View
                        | RelKind::MaterializedView
                        | RelKind::ForeignTable
                ) {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", source.name),
                    ));
                }
                let options = table_like_options(&like.options);
                let source_attributes: Vec<Attribute> =
                    source.visible_attributes().cloned().collect();
                let mut copied_columns: Vec<(i16, i16)> = Vec::new();
                for source_attribute in &source_attributes {
                    if attributes
                        .iter()
                        .any(|existing| !existing.dropped && existing.name == source_attribute.name)
                    {
                        return Err(DbError::new(
                            "42701",
                            format!(
                                "column \"{}\" of relation \"{name}\" already exists",
                                source_attribute.name
                            ),
                        ));
                    }
                    let attnum = next_attnum(&attributes);
                    let mut copy = source_attribute.clone();
                    copy.attnum = attnum;
                    if !options.defaults {
                        copy.default_expr = None;
                    } else if copy.default_expr.is_none() {
                        copy.default_expr = self
                            .ddl
                            .defaults
                            .get(&(source.oid.value(), source_attribute.attnum))
                            .cloned();
                    }
                    if let Some(declared) = self
                        .ddl
                        .declared_types
                        .get(&(source.oid.value(), source_attribute.attnum))
                        .copied()
                        && declared != 0
                    {
                        declared_types.push((attnum, declared));
                    }
                    if options.generated
                        && let Some(expression) = self
                            .ddl
                            .generated_columns
                            .get(&(source.oid.value(), source_attribute.attnum))
                    {
                        like_generated.push((attnum, expression.clone()));
                    }
                    copied_columns.push((source_attribute.attnum, attnum));
                    attributes.push(copy);
                }
                if options.constraints {
                    let source_constraints: Vec<rusty_catalog::ConstraintEntry> = self
                        .catalog
                        .constraints_on(source.oid)
                        .filter(|constraint| {
                            constraint.kind == rusty_catalog::ConstraintKind::Check
                        })
                        .cloned()
                        .collect();
                    for constraint in source_constraints {
                        let Some(expression) = constraint.expression.clone() else {
                            continue;
                        };
                        let mut columns = Vec::with_capacity(constraint.columns.len());
                        let mut names = Vec::with_capacity(constraint.columns.len());
                        let mut valid = true;
                        for source_attnum in &constraint.columns {
                            let Some((_, new_attnum)) = copied_columns
                                .iter()
                                .find(|(old, _)| old == source_attnum)
                            else {
                                valid = false;
                                break;
                            };
                            columns.push(*new_attnum);
                            if let Some(attribute) = source_attributes
                                .iter()
                                .find(|attribute| attribute.attnum == *source_attnum)
                            {
                                names.push(attribute.name.clone());
                            }
                        }
                        if !valid {
                            continue;
                        }
                        let base = if names.is_empty() {
                            format!("{name}_check")
                        } else {
                            format!("{name}_{}_check", names.join("_"))
                        };
                        check_requests.push((None, base, expression, columns));
                    }
                }
                if options.indexes {
                    let source_indexes: Vec<IndexEntry> =
                        self.catalog.indexes_on(source.oid).cloned().collect();
                    for index in source_indexes {
                        // Expression and partial indexes are skipped because
                        // their expressions/predicates are not copied yet.
                        if !index.expressions.is_empty()
                            || index.predicate.is_some()
                            || index.columns.is_empty()
                        {
                            continue;
                        }
                        let mut index_columns = Vec::with_capacity(index.columns.len());
                        let mut valid = true;
                        for source_attnum in &index.columns {
                            if let Some(attribute) = source_attributes
                                .iter()
                                .find(|attribute| attribute.attnum == *source_attnum)
                            {
                                index_columns.push(attribute.name.clone());
                            } else {
                                valid = false;
                                break;
                            }
                        }
                        if !valid {
                            continue;
                        }
                        like_index_requests.push((
                            index.name.clone(),
                            index.unique,
                            index.primary,
                            index_columns,
                        ));
                    }
                }
            }
            for column in &create.columns {
                if attributes
                    .iter()
                    .any(|existing| !existing.dropped && existing.name == column.name.value)
                {
                    return Err(DbError::new(
                        "42701",
                        format!(
                            "column \"{}\" of relation \"{name}\" already exists",
                            column.name.value
                        ),
                    ));
                }
                let serial_oid = serial_type_oid(&column.type_name.words);
                if serial_oid.is_some()
                    && column.constraints.iter().any(|constraint| {
                        matches!(constraint.kind, ColumnConstraintKind::Default(_))
                    })
                {
                    return Err(DbError::new(
                        "42601",
                        format!(
                            "multiple default values specified for column \"{}\" of table \"{name}\"",
                            column.name.value
                        ),
                    ));
                }
                let attnum = next_attnum(&attributes);
                let (mut attribute, declared) =
                    self.build_column_attribute(column, attnum, &name)?;
                if serial_oid.is_some() {
                    serial_requests.push((attnum, column.name.value.clone()));
                }
                if let Some(declared_oid) = declared {
                    if let Some(meta) = self.ddl.types.get(&declared_oid) {
                        if meta.kind == UserTypeKind::Domain && meta.not_null {
                            attribute.not_null = true;
                        }
                    }
                    declared_types.push((attnum, declared_oid));
                }
                for constraint in &column.constraints {
                    match &constraint.kind {
                        ColumnConstraintKind::PrimaryKey => {
                            attribute.not_null = true;
                            unique_requests.push((
                                format!("{name}_pkey"),
                                vec![column.name.clone()],
                                true,
                            ));
                        }
                        ColumnConstraintKind::Unique => {
                            unique_requests.push((
                                format!("{name}_{}_key", column.name.value),
                                vec![column.name.clone()],
                                false,
                            ));
                        }
                        ColumnConstraintKind::Check(expression) => {
                            check_requests.push((
                                constraint.name.as_ref().map(|name| name.value.clone()),
                                format!("{name}_{}_check", column.name.value),
                                rusty_sql::deparse_expr(expression),
                                vec![attnum],
                            ));
                        }
                        ColumnConstraintKind::References(reference) => {
                            foreign_key_requests.push((
                                constraint.name.as_ref().map(|name| name.value.clone()),
                                format!("{name}_{}_fkey", column.name.value),
                                vec![column.name.clone()],
                                reference.clone(),
                            ));
                        }
                        ColumnConstraintKind::NotNull
                        | ColumnConstraintKind::Null
                        | ColumnConstraintKind::Default(_)
                        | ColumnConstraintKind::Collate(_) => {}
                        ColumnConstraintKind::Generated { expr, stored } => {
                            if !*stored {
                                return Err(DbError::new(
                                    sqlstate::FEATURE_NOT_SUPPORTED,
                                    "generated columns with VIRTUAL are not supported",
                                ));
                            }
                            generated_requests.push((
                                attnum,
                                column.name.value.clone(),
                                expr.clone(),
                            ));
                        }
                        ColumnConstraintKind::Identity { always } => {
                            identity_requests.push((
                                attnum,
                                column.name.value.clone(),
                                *always,
                            ));
                        }
                    }
                }
                attributes.push(attribute);
            }
        }

        if !generated_requests.is_empty() {
            let columns: Vec<(String, i16)> = attributes
                .iter()
                .filter(|attribute| !attribute.dropped)
                .map(|attribute| (attribute.name.clone(), attribute.attnum))
                .collect();
            let generated_attnums: BTreeSet<i16> = generated_requests
                .iter()
                .map(|(attnum, _, _)| *attnum)
                .collect();
            for (attnum, column_name, expression) in &generated_requests {
                validate_generated_expression(
                    expression,
                    *attnum,
                    column_name,
                    &columns,
                    &generated_attnums,
                )?;
            }
        }

        for (attnum, column_name, always) in &identity_requests {
            let attribute = attributes
                .iter_mut()
                .find(|attribute| attribute.attnum == *attnum)
                .ok_or_else(|| {
                    DbError::new(
                        sqlstate::INTERNAL_ERROR,
                        format!("identity column \"{column_name}\" is missing"),
                    )
                })?;
            let default = self.create_owned_column_sequence(
                namespace,
                &name,
                column_name,
                owner,
                oid,
                *attnum,
                attribute.type_oid.value(),
                xid,
                command_id,
            )?;
            attribute.default_expr = Some(default);
            self.ddl.identity_columns.insert((oid.value(), *attnum), *always);
        }

        for (attnum, column_name) in &serial_requests {
            let attribute = attributes
                .iter_mut()
                .find(|attribute| attribute.attnum == *attnum)
                .ok_or_else(|| {
                    DbError::new(
                        sqlstate::INTERNAL_ERROR,
                        format!("serial column \"{column_name}\" is missing"),
                    )
                })?;
            let default = self.create_owned_column_sequence(
                namespace,
                &name,
                column_name,
                owner,
                oid,
                *attnum,
                attribute.type_oid.value(),
                xid,
                command_id,
            )?;
            attribute.default_expr = Some(default);
        }

        for constraint in &create.constraints {
            match &constraint.kind {
                rusty_sql::ast::TableConstraintKind::PrimaryKey(columns) => {
                    for column in columns {
                        if let Some(attribute) = attributes
                            .iter_mut()
                            .find(|attribute| !attribute.dropped && attribute.name == column.value)
                        {
                            attribute.not_null = true;
                        }
                    }
                    unique_requests.push((
                        constraint
                            .name
                            .as_ref()
                            .map(|name| name.value.clone())
                            .unwrap_or_else(|| format!("{name}_pkey")),
                        columns.clone(),
                        true,
                    ));
                }
                rusty_sql::ast::TableConstraintKind::Unique(columns) => {
                    unique_requests.push((
                        constraint
                            .name
                            .as_ref()
                            .map(|name| name.value.clone())
                            .unwrap_or_else(|| {
                                format!(
                                    "{name}_{}_key",
                                    columns
                                        .iter()
                                        .map(|column| column.value.as_str())
                                        .collect::<Vec<_>>()
                                        .join("_")
                                )
                            }),
                        columns.clone(),
                        false,
                    ));
                }
                rusty_sql::ast::TableConstraintKind::Check(expression) => {
                    check_requests.push((
                        constraint.name.as_ref().map(|name| name.value.clone()),
                        format!("{name}_check"),
                        rusty_sql::deparse_expr(expression),
                        Vec::new(),
                    ));
                }
                rusty_sql::ast::TableConstraintKind::ForeignKey {
                    columns,
                    references,
                } => {
                    let base_name = format!(
                        "{name}_{}_fkey",
                        columns
                            .iter()
                            .map(|column| column.value.as_str())
                            .collect::<Vec<_>>()
                            .join("_")
                    );
                    foreign_key_requests.push((
                        constraint.name.as_ref().map(|name| name.value.clone()),
                        base_name,
                        columns.clone(),
                        references.clone(),
                    ));
                }
                _ => {}
            }
        }

        for (explicit, base_name, columns, reference) in &foreign_key_requests {
            let mut local_columns = Vec::with_capacity(columns.len());
            for column in columns {
                let attribute = attributes
                    .iter()
                    .find(|attribute| !attribute.dropped && attribute.name == column.value)
                    .ok_or_else(|| DbError::undefined_column(&column.value))?;
                local_columns.push(attribute.attnum);
            }
            let probe_name = explicit.clone().unwrap_or_else(|| base_name.clone());
            let is_self = reference
                .table
                .parts
                .last()
                .is_some_and(|part| part.value == name);
            match self.resolve_foreign_key_target_with_attributes(
                &attributes,
                &local_columns,
                reference,
                &probe_name,
            ) {
                Ok(_) => {}
                Err(error) if is_self && error.code == "42P01" => {}
                Err(error) => return Err(error),
            }
        }

        if let Some((parent, partition)) = &partition_parent {
            let key = parent
                .partition_key
                .clone()
                .ok_or_else(|| DbError::new("42809", "parent is not partitioned"))?;
            relation.partition_bound =
                Some(parse_partition_bound(&partition.bound, &key, &attributes)?);
            self.check_partition_overlap(
                parent.oid,
                oid,
                &name,
                relation.partition_bound.as_ref(),
            )?;
        }
        if let Some(partition_by) = &create.partition_by {
            relation.partition_key = Some(parse_partition_key(partition_by, &attributes)?);
        }
        relation.parents = parents.clone();

        self.catalog.add_relation(relation).map_err(catalog_error)?;
        if xid.is_normal() {
            self.pending_relations.insert(oid.value(), xid.as_u32());
        }
        let schema_name = self
            .catalog
            .namespace_by_oid(namespace)
            .map_or_else(|_| "public".to_owned(), |entry| entry.name.clone());
        self.stats
            .register_relation(oid.value(), &name, &schema_name, false, false, None);
        for attribute in &attributes {
            self.catalog
                .add_attribute(oid, attribute.clone())
                .map_err(catalog_error)?;
        }
        for (attnum, declared) in &declared_types {
            if *declared != 0 {
                self.ddl
                    .declared_types
                    .insert((oid.value(), *attnum), *declared);
            }
        }
        for attribute in &attributes {
            if let Some(default) = &attribute.default_expr {
                self.ddl
                    .defaults
                    .insert((oid.value(), attribute.attnum), default.clone());
            }
        }
        for (attnum, _, expression) in &generated_requests {
            self.ddl.generated_columns.insert(
                (oid.value(), *attnum),
                rusty_sql::deparse_expr(expression),
            );
        }
        for (attnum, expression) in &like_generated {
            self.ddl
                .generated_columns
                .insert((oid.value(), *attnum), expression.clone());
        }
        for (explicit, base_name, expression, columns) in check_requests {
            let constraint_name = match explicit {
                Some(explicit) => {
                    if self
                        .catalog
                        .constraints_on(oid)
                        .any(|constraint| constraint.name == explicit)
                    {
                        return Err(constraint_exists(&explicit, &name));
                    }
                    explicit
                }
                None => self.choose_constraint_name(oid, &base_name),
            };
            self.add_check_constraint(
                oid,
                namespace,
                &constraint_name,
                &expression,
                columns,
                xid,
                command_id,
            )?;
        }

        if relkind != RelKind::PartitionedTable {
            let storage = match method {
                AccessMethod::Heap => {
                    let path = relation_path(&self.data_dir, oid.value());
                    let table = create_heap_storage(&self.data_dir, oid.value(), &path)?;
                    TableStorage::Heap(Box::new(table))
                }
                AccessMethod::Columnar => {
                    // Columnar storage has no WAL support; recovery is heap-only.
                    let path = columnar_path(&self.data_dir, oid.value());
                    TableStorage::Columnar(Box::new(
                        ColumnarTable::create(
                            &path,
                            attributes
                                .iter()
                                .filter(|attribute| !attribute.dropped)
                                .count(),
                            ColumnarOptions::default(),
                        )
                        .map_err(columnar_error)?,
                    ))
                }
            };
            self.relations.insert(oid.value(), storage);
        }
        self.persist_relations()?;
        self.write_relation_rows(oid, xid, command_id)?;
        for attribute in &attributes {
            if attribute.default_expr.is_some() {
                self.insert_attrdef_row(
                    oid,
                    attribute.attnum,
                    attribute.default_expr.as_deref().unwrap_or_default(),
                    xid,
                    command_id,
                )?;
            }
        }
        self.persist_ddl()?;
        if create.temporary {
            self.temporary
                .entry(session_id)
                .or_default()
                .insert(oid.value());
            if on_commit != OnCommitAction::PreserveRows {
                self.temp_on_commit.insert(oid.value(), on_commit);
            }
            if xid != TransactionId::INVALID {
                self.temp_create_xids.insert(oid.value(), xid.as_u32());
            }
        }
        for (index_name, columns, primary) in unique_requests {
            let snapshot = self.snapshot(command_id);
            let lookup_name = index_name.clone();
            let index_columns: Vec<IndexColumn> = columns
                .into_iter()
                .map(|column| IndexColumn {
                    expr: Expr {
                        kind: ExprKind::ColumnRef(rusty_sql::ast::ColumnRef {
                            parts: vec![column],
                        }),
                        span: create.span,
                    },
                    collate: None,
                    opclass: None,
                    opclass_options: Vec::new(),
                    order: None,
                    nulls: None,
                    span: create.span,
                })
                .collect();
            let statement = CreateIndexStmt {
                unique: true,
                concurrently: false,
                if_not_exists: false,
                name: Some(ObjectName {
                    parts: vec![rusty_sql::ast::Ident {
                        value: index_name,
                        quoted: false,
                        span: create.span,
                    }],
                    span: create.span,
                }),
                only: false,
                table: create.name.clone(),
                method: Some(rusty_sql::ast::Ident {
                    value: "btree".to_owned(),
                    quoted: false,
                    span: create.span,
                }),
                columns: index_columns,
                include: Vec::new(),
                storage_parameters: Vec::new(),
                tablespace: None,
                nulls_not_distinct: false,
                where_clause: None,
                span: create.span,
            };
            self.create_index(&statement, &snapshot, xid, command_id)?;
            if primary
                && let Some(index) = self
                    .indexes
                    .values_mut()
                    .find(|index| index.entry.relation == oid && index.entry.name == lookup_name)
            {
                index.entry.primary = true;
            }
        }
        for (base_name, unique, primary, columns) in like_index_requests {
            let mut index_name = base_name.clone();
            let mut suffix = 1u32;
            while self
                .indexes
                .values()
                .any(|index| index.entry.name == index_name)
                || self.catalog.relation_in(namespace, &index_name).is_ok()
                || self
                    .catalog
                    .constraints_on(oid)
                    .any(|constraint| constraint.name == index_name)
            {
                index_name = format!("{base_name}{suffix}");
                suffix += 1;
            }
            let idents: Vec<rusty_sql::ast::Ident> = columns
                .iter()
                .map(|column| rusty_sql::ast::Ident {
                    value: column.clone(),
                    quoted: false,
                    span: create.span,
                })
                .collect();
            let snapshot = self.snapshot(command_id);
            self.create_column_index(
                &create.name,
                index_name.clone(),
                unique,
                &idents,
                &snapshot,
                xid,
                command_id,
            )?;
            if primary
                && let Some(index) = self
                    .indexes
                    .values_mut()
                    .find(|index| index.entry.relation == oid && index.entry.name == index_name)
            {
                index.entry.primary = true;
                let updated_entry = index.entry.clone();
                let _ = self.catalog.drop_index(updated_entry.oid);
                self.catalog
                    .add_index(updated_entry)
                    .map_err(catalog_error)?;
            }
        }
        let has_foreign_keys = !foreign_key_requests.is_empty();
        for (explicit, base_name, columns, reference) in foreign_key_requests {
            let constraint_name = match explicit {
                Some(explicit) => {
                    if self
                        .catalog
                        .constraints_on(oid)
                        .any(|constraint| constraint.name == explicit)
                    {
                        return Err(constraint_exists(&explicit, &name));
                    }
                    explicit
                }
                None => self.choose_constraint_name(oid, &base_name),
            };
            let current = self
                .catalog
                .relation_by_oid(oid)
                .map_err(catalog_error)?
                .clone();
            let mut local_columns = Vec::with_capacity(columns.len());
            for column in &columns {
                let attribute = current
                    .attribute(&column.value)
                    .map_err(|_| DbError::undefined_column(&column.value))?;
                local_columns.push(attribute.attnum);
            }
            let (referenced_oid, referenced_columns) = self.resolve_foreign_key_target(
                oid,
                &local_columns,
                &reference,
                &constraint_name,
            )?;
            self.add_foreign_key_constraint(
                oid,
                namespace,
                &constraint_name,
                local_columns,
                referenced_oid,
                referenced_columns,
                reference_action(reference.on_delete),
                reference_action(reference.on_update),
                xid,
                command_id,
            )?;
        }
        if has_foreign_keys {
            self.persist_ddl()?;
        }
        Ok(QueryResult::command("CREATE TABLE"))
    }

    /// Resolves a user name to a role OID, falling back to the bootstrap
    /// superuser.
    fn owner_oid(&self, user: &str) -> Oid {
        self.catalog
            .role(user)
            .map(|role| role.oid)
            .unwrap_or(BOOTSTRAP_SUPERUSER)
    }

    /// Resolves a role name for `OWNER TO`, reporting PostgreSQL's error when
    /// it is missing.
    fn require_role_oid(&self, name: &str) -> Result<Oid, DbError> {
        self.catalog
            .role(name)
            .map(|role| role.oid)
            .map_err(|_| DbError::new("42704", format!("role \"{name}\" does not exist")))
    }

    /// Maps a declared type OID to the type OID the executor operates on.
    fn exec_type_oid(&self, oid: u32) -> u32 {
        let mut current = oid;
        for _ in 0..32 {
            match self.ddl.types.get(&current) {
                Some(meta) => match meta.kind {
                    UserTypeKind::Domain => {
                        if meta.base_type == 0 || meta.base_type == current {
                            return oid::OID_TEXT;
                        }
                        current = meta.base_type;
                    }
                    UserTypeKind::Enum | UserTypeKind::Composite => return oid::OID_TEXT,
                    UserTypeKind::Base => return current,
                },
                None => return current,
            }
        }
        oid::OID_TEXT
    }

    /// Resolves a parsed type name into `(declared OID, execution OID)`.
    fn resolve_declared_type(&self, words: &[String]) -> Result<(u32, u32), DbError> {
        if let Some(oid) = builtin_type_oid(words) {
            return Ok((oid, oid));
        }
        let name = words.join(" ");
        // The parser joins schema-qualified type names into one dotted word.
        if let Some((schema, type_name)) = name.rsplit_once('.') {
            if let Ok(namespace) = self.catalog.namespace(schema) {
                if let Ok(entry) = self.catalog.type_in(namespace.oid, type_name) {
                    let oid = entry.oid.value();
                    if oid >= rusty_catalog::FIRST_NORMAL_OBJECT_ID.value() {
                        return Ok((oid, self.exec_type_oid(oid)));
                    }
                    return Ok((oid, oid));
                }
            }
        }
        match self.catalog.type_entry(&name) {
            Ok(entry) if entry.oid.value() >= rusty_catalog::FIRST_NORMAL_OBJECT_ID.value() => {
                let oid = entry.oid.value();
                Ok((oid, self.exec_type_oid(oid)))
            }
            Ok(entry) => {
                let oid = entry.oid.value();
                Ok((oid, oid))
            }
            Err(_) => Err(DbError::new(
                "42704",
                format!("type \"{name}\" does not exist"),
            )),
        }
    }

    /// Returns the default expression that applies to a column, preferring the
    /// current default of a declared domain over a possibly stale value
    /// copied onto the attribute.
    fn effective_column_default(&self, relation: Oid, attribute: &Attribute) -> Option<String> {
        if let Some(default) = &attribute.default_expr {
            return Some(default.clone());
        }
        let Some(&declared) = self
            .ddl
            .declared_types
            .get(&(relation.value(), attribute.attnum))
        else {
            return None;
        };
        let mut current = declared;
        for _ in 0..32 {
            let Some(meta) = self.ddl.types.get(&current) else {
                break;
            };
            if meta.kind != UserTypeKind::Domain {
                break;
            }
            if let Some(default) = &meta.default_expr {
                return Some(default.clone());
            }
            if meta.base_type == 0 || meta.base_type == current {
                break;
            }
            let next_is_domain = self
                .ddl
                .types
                .get(&meta.base_type)
                .is_some_and(|base| base.kind == UserTypeKind::Domain);
            if !next_is_domain {
                break;
            }
            current = meta.base_type;
        }
        None
    }

    /// Builds one catalog attribute from a column definition, including its
    /// type, `NOT NULL` and `DEFAULT`.
    fn build_column_attribute(
        &self,
        column: &ColumnDef,
        attnum: i16,
        _relation_name: &str,
    ) -> Result<(Attribute, Option<u32>), DbError> {
        let serial_oid = serial_type_oid(&column.type_name.words);
        let (declared_oid, exec_oid) = match serial_oid {
            Some(type_oid) => (type_oid, type_oid),
            None => self.resolve_declared_type(&column.type_name.words)?,
        };
        let mut attribute = Attribute::new(&column.name.value, Oid::new(exec_oid), attnum)
            .map_err(catalog_error)?;
        if serial_oid.is_some() {
            attribute.not_null = true;
        }
        let mut declared = None;
        if declared_oid != exec_oid {
            declared = Some(declared_oid);
        }
        for constraint in &column.constraints {
            match &constraint.kind {
                ColumnConstraintKind::NotNull => attribute.not_null = true,
                ColumnConstraintKind::Null => {}
                ColumnConstraintKind::Default(expr) => {
                    attribute.default_expr = Some(rusty_sql::deparse_expr(expr));
                }
                ColumnConstraintKind::PrimaryKey
                | ColumnConstraintKind::Unique
                | ColumnConstraintKind::Check(_)
                | ColumnConstraintKind::References(_) => {}
                ColumnConstraintKind::Collate(collation) => validate_collation_name(collation)?,
                ColumnConstraintKind::Identity { .. } => attribute.not_null = true,
                ColumnConstraintKind::Generated { stored, .. } => {
                    if !*stored {
                        return Err(DbError::new(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "generated columns with VIRTUAL are not supported",
                        ));
                    }
                }
            }
        }
        if let Some(meta) = self.ddl.types.get(&declared_oid)
            && meta.kind == UserTypeKind::Domain
            && meta.not_null
        {
            attribute.not_null = true;
        }
        Ok((attribute, declared))
    }

    /// Collects the `CHECK` constraints of every relation for row-level
    /// enforcement during DML.
    fn collect_check_constraints(&self) -> BTreeMap<u32, Vec<CheckConstraint>> {
        let mut checks_by_relation = BTreeMap::new();
        for relation in self.catalog.relations() {
            let columns: Vec<String> = relation
                .visible_attributes()
                .map(|attribute| attribute.name.clone())
                .collect();
            let checks: Vec<CheckConstraint> = self
                .catalog
                .constraints_on(relation.oid)
                .filter(|constraint| constraint.kind == rusty_catalog::ConstraintKind::Check)
                .filter_map(|constraint| {
                    let expression = constraint.expression.clone()?;
                    Some(CheckConstraint {
                        relation: relation.name.clone(),
                        name: constraint.name.clone(),
                        expression,
                        columns: columns.clone(),
                    })
                })
                .collect();
            if !checks.is_empty() {
                checks_by_relation.insert(relation.oid.value(), checks);
            }
        }
        checks_by_relation
    }

    /// Collects the domain NOT NULL and CHECK constraints of every relation
    /// for row-level enforcement during DML.
    fn collect_domain_constraints(&self) -> BTreeMap<u32, Vec<DomainConstraint>> {
        let mut constraints_by_relation = BTreeMap::new();
        for relation in self.catalog.relations() {
            if relation.is_system() {
                continue;
            }
            let mut constraints = Vec::new();
            for (position, attribute) in relation.visible_attributes().enumerate() {
                let Some(&declared) = self
                    .ddl
                    .declared_types
                    .get(&(relation.oid.value(), attribute.attnum))
                else {
                    continue;
                };
                let mut current = declared;
                for _ in 0..32 {
                    let Some(meta) = self.ddl.types.get(&current) else {
                        break;
                    };
                    if meta.kind != UserTypeKind::Domain {
                        break;
                    }
                    if meta.not_null {
                        constraints.push(DomainConstraint {
                            column: position,
                            domain_name: meta.name.clone(),
                            check_name: None,
                            expression: String::new(),
                        });
                    }
                    for check in &meta.checks {
                        constraints.push(DomainConstraint {
                            column: position,
                            domain_name: meta.name.clone(),
                            check_name: Some(check.name.clone()),
                            expression: check.expr.clone(),
                        });
                    }
                    if meta.base_type == 0 || meta.base_type == current {
                        break;
                    }
                    current = meta.base_type;
                }
            }
            if !constraints.is_empty() {
                constraints_by_relation.insert(relation.oid.value(), constraints);
            }
        }
        constraints_by_relation
    }

    /// Collects the generated column definitions of every relation for DML.
    fn collect_generated_columns(&self) -> BTreeMap<u32, Vec<GeneratedColumnDef>> {
        let mut generated = BTreeMap::new();
        for relation in self.catalog.relations() {
            let defs = self.generated_columns_of(relation);
            if !defs.is_empty() {
                generated.insert(relation.oid.value(), defs);
            }
        }
        generated
    }

    /// Builds the generated column definitions of one relation.
    fn generated_columns_of(&self, relation: &Relation) -> Vec<GeneratedColumnDef> {
        let mut defs = Vec::new();
        for (position, attribute) in relation.visible_attributes().enumerate() {
            if let Some(expression) = self
                .ddl
                .generated_columns
                .get(&(relation.oid.value(), attribute.attnum))
            {
                defs.push(GeneratedColumnDef {
                    position,
                    name: attribute.name.clone(),
                    expression: expression.clone(),
                    type_oid: attribute.type_oid.value(),
                });
            }
        }
        defs
    }

    /// Computes the generated columns of one row of a relation in place.
    fn compute_generated_columns_row(
        &self,
        relation: &Relation,
        row: &mut [Datum],
    ) -> Result<(), DbError> {
        let defs = self.generated_columns_of(relation);
        if defs.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = relation
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        evaluate_generated_columns(&defs, &names, row)
    }

    /// Collects the method, column layout and defaults of every relation for
    /// foreign key enforcement during DML.
    fn collect_relation_runtime(&self) -> BTreeMap<u32, RelationRuntime> {
        let mut runtime = BTreeMap::new();
        for relation in self.catalog.relations() {
            if relation.is_system() {
                continue;
            }
            let visible: Vec<&Attribute> = relation.visible_attributes().collect();
            runtime.insert(
                relation.oid.value(),
                RelationRuntime {
                    method: AccessMethod::from_name(&relation.options.access_method),
                    attnums: visible
                        .iter()
                        .map(|attribute| attribute.attnum)
                        .collect(),
                    names: visible
                        .iter()
                        .map(|attribute| attribute.name.clone())
                        .collect(),
                    type_oids: visible
                        .iter()
                        .map(|attribute| attribute.type_oid.value())
                        .collect(),
                    defaults: visible
                        .iter()
                        .map(|attribute| {
                            attribute.default_expr.clone().or_else(|| {
                                self.ddl
                                    .defaults
                                    .get(&(relation.oid.value(), attribute.attnum))
                                    .cloned()
                            })
                        })
                        .collect(),
                },
            );
        }
        runtime
    }

    /// Builds the runtime foreign key definitions from the catalog.
    fn collect_foreign_keys(
        &self,
        runtime: &BTreeMap<u32, RelationRuntime>,
    ) -> Vec<ForeignKeyDef> {
        let mut result = Vec::new();
        for constraint in self.catalog.constraints() {
            if constraint.kind != rusty_catalog::ConstraintKind::ForeignKey {
                continue;
            }
            let child_oid = constraint.relation;
            let parent_oid = constraint.referenced_relation;
            let (Some(child_runtime), Some(parent_runtime)) = (
                runtime.get(&child_oid.value()),
                runtime.get(&parent_oid.value()),
            ) else {
                continue;
            };
            let Some(child_columns) = constraint
                .columns
                .iter()
                .map(|attnum| child_runtime.position(*attnum))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let Some(parent_columns) = constraint
                .referenced_columns
                .iter()
                .map(|attnum| parent_runtime.position(*attnum))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            if child_columns.is_empty() || child_columns.len() != parent_columns.len() {
                continue;
            }
            let child_name = self
                .catalog
                .relation_by_oid(child_oid)
                .map(|relation| relation.name.clone())
                .unwrap_or_default();
            let parent_name = self
                .catalog
                .relation_by_oid(parent_oid)
                .map(|relation| relation.name.clone())
                .unwrap_or_default();
            let child_types = child_columns
                .iter()
                .map(|position| {
                    child_runtime
                        .type_oids
                        .get(*position)
                        .copied()
                        .unwrap_or(oid::OID_TEXT)
                })
                .collect();
            let child_defaults = child_columns
                .iter()
                .map(|position| child_runtime.defaults.get(*position).cloned().flatten())
                .collect();
            result.push(ForeignKeyDef {
                name: constraint.name.clone(),
                child_oid: child_oid.value(),
                child_name,
                child_columns,
                child_types,
                child_defaults,
                parent_oid: parent_oid.value(),
                parent_name,
                parent_columns,
                on_delete: constraint.on_delete,
                on_update: constraint.on_update,
            });
        }
        result
    }

    /// Chooses a non-conflicting default constraint name for a relation.
    fn choose_constraint_name(&self, relation: Oid, base: &str) -> String {
        if !self
            .catalog
            .constraints_on(relation)
            .any(|constraint| constraint.name == base)
        {
            return base.to_owned();
        }
        for suffix in 1..u32::MAX {
            let candidate = format!("{base}{suffix}");
            if !self
                .catalog
                .constraints_on(relation)
                .any(|constraint| constraint.name == candidate)
            {
                return candidate;
            }
        }
        base.to_owned()
    }

    /// Adds a `CHECK` constraint to the catalog, the `pg_constraint` heap and
    /// returns its OID.
    #[allow(clippy::too_many_arguments)]
    fn add_check_constraint(
        &mut self,
        relation_oid: Oid,
        namespace: Oid,
        name: &str,
        expression: &str,
        columns: Vec<i16>,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<Oid, DbError> {
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let entry = rusty_catalog::ConstraintEntry::new(
            oid,
            name,
            namespace,
            relation_oid,
            rusty_catalog::ConstraintKind::Check,
        )
        .map_err(catalog_error)?
        .with_columns(columns.clone())
        .with_expression(expression);
        self.catalog
            .add_constraint(entry.clone())
            .map_err(catalog_error)?;
        self.ddl.table_checks.insert(
            oid.value(),
            TableCheckMeta {
                oid: oid.value(),
                name: entry.name.clone(),
                namespace: namespace.value(),
                relation: relation_oid.value(),
                columns: columns.clone(),
                expression: expression.to_owned(),
            },
        );
        let conkey = if columns.is_empty() {
            Datum::Null
        } else {
            Datum::Text(
                columns
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        };
        self.insert_system_row(
            rusty_catalog::PG_CONSTRAINT_RELATION,
            &[
                ("oid", Datum::Oid(entry.oid.value())),
                ("conname", Datum::Text(entry.name.clone())),
                ("connamespace", Datum::Oid(entry.namespace.value())),
                ("conrelid", Datum::Oid(entry.relation.value())),
                ("contype", Datum::Text(entry.kind.code().to_string())),
                ("conkey", conkey),
                ("consrc", Datum::Text(expression.to_owned())),
                ("conindid", Datum::Oid(Oid::INVALID.value())),
                ("confrelid", Datum::Oid(Oid::INVALID.value())),
                ("confkey", Datum::Null),
                ("confdeltype", Datum::Text("a".to_owned())),
                ("confupdtype", Datum::Text("a".to_owned())),
            ],
            xid,
            command_id,
        )?;
        Ok(oid)
    }

    /// Resolves and validates the referenced table, columns, uniqueness and
    /// types of a foreign key.
    fn resolve_foreign_key_target(
        &self,
        child_oid: Oid,
        local_columns: &[i16],
        reference: &rusty_sql::ast::Reference,
        constraint_name: &str,
    ) -> Result<(Oid, Vec<i16>), DbError> {
        let child = self
            .catalog
            .relation_by_oid(child_oid)
            .map_err(catalog_error)?
            .clone();
        let child_attributes: Vec<Attribute> = child.columns.clone();
        self.resolve_foreign_key_target_with_attributes(
            &child_attributes,
            local_columns,
            reference,
            constraint_name,
        )
    }

    /// Resolves and validates the referenced table for a foreign key whose
    /// referencing columns are described by `child_attributes`.
    fn resolve_foreign_key_target_with_attributes(
        &self,
        child_attributes: &[Attribute],
        local_columns: &[i16],
        reference: &rusty_sql::ast::Reference,
        constraint_name: &str,
    ) -> Result<(Oid, Vec<i16>), DbError> {
        let parent = self.resolve_relation(&reference.table)?.clone();
        if !matches!(parent.relkind, RelKind::Table | RelKind::PartitionedTable) {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a table", parent.name),
            ));
        }
        let parent_columns: Vec<i16> = if reference.columns.is_empty() {
            let Some(columns) = self.primary_key_columns(&parent) else {
                return Err(DbError::new(
                    "42830",
                    format!(
                        "there is no primary key for referenced table \"{}\"",
                        parent.name
                    ),
                ));
            };
            columns
        } else {
            let mut columns = Vec::with_capacity(reference.columns.len());
            for column in &reference.columns {
                let attribute = parent
                    .attribute(&column.value)
                    .map_err(|_| DbError::undefined_column(&column.value))?;
                columns.push(attribute.attnum);
            }
            columns
        };
        if parent_columns.len() != local_columns.len() {
            return Err(DbError::new(
                "42830",
                "number of referencing and referenced columns for foreign key disagree",
            ));
        }
        if !self.has_unique_key(&parent, &parent_columns) {
            return Err(DbError::new(
                "42830",
                format!(
                    "there is no unique constraint matching given keys for referenced table \"{}\"",
                    parent.name
                ),
            ));
        }
        for (local, referenced) in local_columns.iter().zip(&parent_columns) {
            let child_attribute = child_attributes
                .iter()
                .find(|attribute| attribute.attnum == *local)
                .ok_or_else(|| {
                    DbError::new(
                        sqlstate::INTERNAL_ERROR,
                        format!("referencing column {local} is missing"),
                    )
                })?;
            let parent_attribute = parent
                .attribute_by_number(*referenced)
                .map_err(catalog_error)?;
            if child_attribute.type_oid != parent_attribute.type_oid {
                let child_type = self
                    .catalog
                    .type_by_oid(child_attribute.type_oid)
                    .map(|entry| entry.name.clone())
                    .unwrap_or_else(|_| format!("oid {}", child_attribute.type_oid.value()));
                let parent_type = self
                    .catalog
                    .type_by_oid(parent_attribute.type_oid)
                    .map(|entry| entry.name.clone())
                    .unwrap_or_else(|_| format!("oid {}", parent_attribute.type_oid.value()));
                return Err(DbError::new(
                    "42804",
                    format!("foreign key constraint \"{constraint_name}\" cannot be implemented"),
                )
                .with_detail(format!(
                    "Key columns \"{}\" of the referencing table and \"{}\" of the referenced table are of incompatible types: {child_type} and {parent_type}.",
                    child_attribute.name, parent_attribute.name
                )));
            }
        }
        Ok((parent.oid, parent_columns))
    }

    /// Finds the primary key columns of a relation from its indexes or
    /// constraints.
    fn primary_key_columns(&self, relation: &Relation) -> Option<Vec<i16>> {
        if let Some(columns) = self
            .indexes
            .values()
            .find(|index| index.entry.relation == relation.oid && index.entry.primary)
            .map(|index| index.entry.columns.clone())
            && !columns.is_empty()
        {
            return Some(columns);
        }
        if let Some(columns) = self
            .catalog
            .indexes_on(relation.oid)
            .find(|index| index.primary && !index.columns.is_empty())
            .map(|index| index.columns.clone())
        {
            return Some(columns);
        }
        if let Some(columns) = self
            .catalog
            .constraints_on(relation.oid)
            .find(|constraint| {
                constraint.kind == rusty_catalog::ConstraintKind::PrimaryKey
                    && !constraint.columns.is_empty()
            })
            .map(|constraint| constraint.columns.clone())
        {
            return Some(columns);
        }
        let pkey_name = format!("{}_pkey", relation.name);
        self.indexes
            .values()
            .find(|index| index.entry.relation == relation.oid && index.entry.name == pkey_name)
            .map(|index| index.entry.columns.clone())
    }

    /// Returns whether a relation has a unique constraint or unique index over
    /// exactly `columns`.
    fn has_unique_key(&self, relation: &Relation, columns: &[i16]) -> bool {
        self.catalog.indexes_on(relation.oid).any(|index| {
            index.unique
                && index.predicate.is_none()
                && index.expressions.is_empty()
                && same_column_set(&index.columns, columns)
        }) || self.indexes.values().any(|index| {
            index.entry.relation == relation.oid
                && index.entry.unique
                && index.entry.predicate.is_none()
                && index.entry.expressions.is_empty()
                && same_column_set(&index.entry.columns, columns)
        }) || self.catalog.constraints_on(relation.oid).any(|constraint| {
            matches!(
                constraint.kind,
                rusty_catalog::ConstraintKind::PrimaryKey
                    | rusty_catalog::ConstraintKind::Unique
            ) && same_column_set(&constraint.columns, columns)
        })
    }

    /// Validates all existing rows of a table against a foreign key before
    /// the constraint is added by `ALTER TABLE`.
    #[allow(clippy::too_many_arguments)]
    fn validate_foreign_key_existing(
        &mut self,
        child_oid: Oid,
        child_columns: &[i16],
        parent_oid: Oid,
        parent_columns: &[i16],
        constraint_name: &str,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<(), DbError> {
        let child_relation = self
            .catalog
            .relation_by_oid(child_oid)
            .map_err(catalog_error)?
            .clone();
        let parent_relation = self
            .catalog
            .relation_by_oid(parent_oid)
            .map_err(catalog_error)?
            .clone();
        let child_positions = visible_positions(&child_relation, child_columns)?;
        let parent_positions = visible_positions(&parent_relation, parent_columns)?;
        let parent_rows = self.relation_rows_for_index(parent_oid, snapshot, xid)?;
        let child_rows = self.relation_rows_for_index(child_oid, snapshot, xid)?;
        for (values, _, _) in child_rows {
            let Some(key) = extract_key(&values, &child_positions) else {
                continue;
            };
            if !parent_rows
                .iter()
                .any(|(parent_values, _, _)| key_matches(parent_values, &parent_positions, &key))
            {
                return Err(foreign_key_child_violation(
                    &child_relation.name,
                    constraint_name,
                ));
            }
        }
        Ok(())
    }

    /// Adds a `FOREIGN KEY` constraint to the catalog, the `pg_constraint`
    /// heap and the persisted DDL state.
    #[allow(clippy::too_many_arguments)]
    fn add_foreign_key_constraint(
        &mut self,
        relation_oid: Oid,
        namespace: Oid,
        name: &str,
        columns: Vec<i16>,
        referenced_relation: Oid,
        referenced_columns: Vec<i16>,
        on_delete: ForeignKeyAction,
        on_update: ForeignKeyAction,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<Oid, DbError> {
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let entry = rusty_catalog::ConstraintEntry::new(
            oid,
            name,
            namespace,
            relation_oid,
            rusty_catalog::ConstraintKind::ForeignKey,
        )
        .map_err(catalog_error)?
        .with_columns(columns.clone())
        .with_referenced_relation(referenced_relation)
        .with_referenced_columns(referenced_columns.clone())
        .with_on_delete(on_delete)
        .with_on_update(on_update);
        self.catalog
            .add_constraint(entry.clone())
            .map_err(catalog_error)?;
        self.ddl.foreign_keys.insert(
            oid.value(),
            TableForeignKeyMeta {
                oid: oid.value(),
                name: entry.name.clone(),
                namespace: namespace.value(),
                relation: relation_oid.value(),
                columns: columns.clone(),
                referenced_relation: referenced_relation.value(),
                referenced_columns: referenced_columns.clone(),
                on_delete,
                on_update,
            },
        );
        let conkey = Datum::Text(
            columns
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        );
        let confkey = Datum::Text(
            referenced_columns
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        );
        self.insert_system_row(
            rusty_catalog::PG_CONSTRAINT_RELATION,
            &[
                ("oid", Datum::Oid(entry.oid.value())),
                ("conname", Datum::Text(entry.name.clone())),
                ("connamespace", Datum::Oid(entry.namespace.value())),
                ("conrelid", Datum::Oid(entry.relation.value())),
                ("contype", Datum::Text("f".to_owned())),
                ("conkey", conkey),
                ("consrc", Datum::Null),
                ("conindid", Datum::Oid(Oid::INVALID.value())),
                ("confrelid", Datum::Oid(referenced_relation.value())),
                ("confkey", confkey),
                ("confdeltype", Datum::Text(on_delete.code().to_string())),
                ("confupdtype", Datum::Text(on_update.code().to_string())),
            ],
            xid,
            command_id,
        )?;
        Ok(oid)
    }

    /// Removes a constraint from the catalog, its `pg_constraint` row and any
    /// backing unique index.
    fn drop_constraint_entry(
        &mut self,
        constraint_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let entry = self.catalog.constraint_by_oid(constraint_oid).ok().cloned();
        self.catalog
            .drop_constraint(constraint_oid)
            .map_err(catalog_error)?;
        self.ddl.table_checks.remove(&constraint_oid.value());
        self.ddl.foreign_keys.remove(&constraint_oid.value());
        self.remove_constraint_rows(constraint_oid, snapshot, xid, command_id)?;
        if let Some(entry) = entry {
            if entry.kind.has_index() {
                let index_oid = if entry.index_oid != Oid::INVALID {
                    Some(entry.index_oid.value())
                } else {
                    self.indexes
                        .values()
                        .find(|index| {
                            index.entry.relation == entry.relation
                                && index.entry.name == entry.name
                        })
                        .map(|index| index.entry.oid.value())
                };
                if let Some(index_oid) = index_oid {
                    self.drop_index_oid(index_oid, snapshot, xid, command_id)?;
                }
            }
        }
        Ok(())
    }

    /// Adds a `UNIQUE` or `PRIMARY KEY` constraint backed by a unique index.
    #[allow(clippy::too_many_arguments)]
    fn add_index_constraint(
        &mut self,
        relation: &Relation,
        table: &ObjectName,
        explicit_name: Option<&str>,
        columns: &[rusty_sql::ast::Ident],
        primary: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let mut attnums = Vec::with_capacity(columns.len());
        for column in columns {
            let attribute = relation
                .attribute(&column.value)
                .map_err(|_| DbError::undefined_column(&column.value))?;
            if attnums.contains(&attribute.attnum) {
                return Err(DbError::new(
                    "42701",
                    format!(
                        "column \"{}\" appears twice in {} constraint",
                        column.value,
                        if primary { "primary key" } else { "unique" }
                    ),
                ));
            }
            attnums.push(attribute.attnum);
        }
        if attnums.is_empty() {
            return Err(DbError::new(
                "42601",
                "constraint requires at least one column",
            ));
        }
        let constraint_name = match explicit_name {
            Some(name) => {
                if self
                    .catalog
                    .constraints_on(relation.oid)
                    .any(|constraint| constraint.name == name)
                    || self.indexes.values().any(|index| {
                        index.entry.relation == relation.oid && index.entry.name == name
                    })
                {
                    return Err(constraint_exists(name, &relation.name));
                }
                name.to_owned()
            }
            None => {
                let base = if primary {
                    format!("{}_pkey", relation.name)
                } else {
                    format!(
                        "{}_{}_key",
                        relation.name,
                        columns
                            .iter()
                            .map(|column| column.value.as_str())
                            .collect::<Vec<_>>()
                            .join("_")
                    )
                };
                self.choose_index_constraint_name(relation.oid, &base)
            }
        };
        if primary {
            let rows = self.relation_rows_for_index(relation.oid, snapshot, xid)?;
            for attnum in &attnums {
                let attribute = relation
                    .columns
                    .iter()
                    .find(|attribute| attribute.attnum == *attnum && !attribute.dropped)
                    .ok_or_else(|| {
                        DbError::new(sqlstate::INTERNAL_ERROR, "constraint column disappeared")
                    })?;
                let position = relation
                    .visible_attributes()
                    .position(|candidate| candidate.attnum == *attnum)
                    .unwrap_or(0);
                for (values, _, _) in &rows {
                    if values.get(position).is_none_or(Datum::is_null) {
                        return Err(DbError::new(
                            "23502",
                            format!(
                                "column \"{}\" of relation \"{}\" contains null values",
                                attribute.name, relation.name
                            ),
                        ));
                    }
                }
            }
            let mut updated = relation.clone();
            for attribute in &mut updated.columns {
                if attnums.contains(&attribute.attnum) {
                    attribute.not_null = true;
                }
            }
            self.catalog
                .replace_relation(updated)
                .map_err(catalog_error)?;
            for attnum in &attnums {
                let attribute = self
                    .catalog
                    .attribute_by_number(relation.oid, *attnum)
                    .map_err(catalog_error)?
                    .clone();
                self.update_attribute_row(relation.oid, &attribute, snapshot, xid, command_id)?;
            }
        }
        self.create_column_index(
            table,
            constraint_name.clone(),
            true,
            columns,
            snapshot,
            xid,
            command_id,
        )?;
        let index_oid = self
            .indexes
            .values()
            .find(|index| {
                index.entry.relation == relation.oid && index.entry.name == constraint_name
            })
            .map(|index| index.entry.oid)
            .ok_or_else(|| {
                DbError::new(sqlstate::INTERNAL_ERROR, "created constraint index is missing")
            })?;
        if primary {
            if let Some(index) = self.indexes.get_mut(&index_oid.value()) {
                index.entry.primary = true;
                let updated_entry = index.entry.clone();
                let _ = self.catalog.drop_index(updated_entry.oid);
                self.catalog
                    .add_index(updated_entry)
                    .map_err(catalog_error)?;
            }
        }
        let constraint_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let kind = if primary {
            rusty_catalog::ConstraintKind::PrimaryKey
        } else {
            rusty_catalog::ConstraintKind::Unique
        };
        let entry = rusty_catalog::ConstraintEntry::new(
            constraint_oid,
            &constraint_name,
            relation.namespace,
            relation.oid,
            kind,
        )
        .map_err(catalog_error)?
        .with_columns(attnums.clone())
        .with_index(index_oid);
        self.catalog
            .add_constraint(entry.clone())
            .map_err(catalog_error)?;
        self.insert_system_row(
            rusty_catalog::PG_CONSTRAINT_RELATION,
            &[
                ("oid", Datum::Oid(entry.oid.value())),
                ("conname", Datum::Text(entry.name.clone())),
                ("connamespace", Datum::Oid(entry.namespace.value())),
                ("conrelid", Datum::Oid(entry.relation.value())),
                ("contype", Datum::Text(entry.kind.code().to_string())),
                (
                    "conkey",
                    Datum::Text(
                        attnums
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                ),
                ("consrc", Datum::Null),
                ("conindid", Datum::Oid(index_oid.value())),
                ("confrelid", Datum::Oid(Oid::INVALID.value())),
                ("confkey", Datum::Null),
                ("confdeltype", Datum::Text("a".to_owned())),
                ("confupdtype", Datum::Text("a".to_owned())),
            ],
            xid,
            command_id,
        )?;
        Ok(())
    }

    /// Chooses a constraint name that collides with neither a constraint nor
    /// an index of the relation.
    fn choose_index_constraint_name(&self, relation: Oid, base: &str) -> String {
        let taken = |candidate: &str| {
            self.catalog
                .constraints_on(relation)
                .any(|constraint| constraint.name == candidate)
                || self.indexes.values().any(|index| {
                    index.entry.relation == relation && index.entry.name == candidate
                })
        };
        if !taken(base) {
            return base.to_owned();
        }
        for suffix in 1..u32::MAX {
            let candidate = format!("{base}{suffix}");
            if !taken(&candidate) {
                return candidate;
            }
        }
        base.to_owned()
    }

    /// Marks the `pg_constraint` row of a dropped constraint deleted.
    fn remove_constraint_rows(
        &mut self,
        constraint_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let raw = constraint_oid.value();
        let oid_column = self.system_column(rusty_catalog::PG_CONSTRAINT_RELATION, "oid")?;
        self.delete_system_rows(
            rusty_catalog::PG_CONSTRAINT_RELATION,
            |row| row.get(oid_column) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    /// Collects the database then role parameter defaults for a new session.
    ///
    /// The role settings come last so that they override the database
    /// settings when applied in order.
    fn session_settings(&self, database: &str, user: &str) -> Vec<(String, String)> {
        let mut settings = Vec::new();
        if let Some(meta) = self
            .ddl
            .databases
            .values()
            .find(|meta| meta.name == database)
        {
            settings.extend(
                meta.settings
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
        if let Some(meta) = self.ddl.roles.values().find(|meta| meta.entry.name == user) {
            settings.extend(
                meta.settings
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
        settings
    }

    /// Persists engine DDL metadata to `global/ddl.catalog`.
    fn persist_ddl(&self) -> Result<(), DbError> {
        write_ddl_state(&self.ddl_path, &self.ddl)?;
        self.refresh_catalog_introspect();
        Ok(())
    }

    /// Installs a snapshot of catalog/DDL definitions for `pg_get_*` builtins.
    fn refresh_catalog_introspect(&self) {
        let mut data = CatalogIntrospectData::default();
        for (oid, view) in &self.ddl.views {
            data.viewdefs.insert(*oid, view.query.clone());
        }
        for index in self.catalog.indexes() {
            if let Some(def) = self.catalog.indexdef(index.oid) {
                data.indexdefs.insert(index.oid.value(), def);
            }
        }
        for constraint in self.catalog.constraints() {
            if let Some(def) = self.catalog.constraintdef(constraint.oid) {
                data.constraintdefs.insert(constraint.oid.value(), def);
            }
        }
        for ((relation, attnum), expr) in &self.ddl.defaults {
            data.column_defaults.insert((*relation, *attnum), expr.clone());
        }
        for meta in self.ddl.types.values() {
            if meta.kind == UserTypeKind::Enum {
                data.enums.insert(meta.oid, meta.labels.clone());
                data.enum_names.insert(meta.name.to_ascii_lowercase(), meta.oid);
            }
        }
        // Also include defaults visible in the catalog but not mirrored in DDL.
        for relation in self.catalog.relations() {
            for attr in relation.visible_attributes() {
                if attr.default_expr.is_some() || self.catalog.column_default(relation.oid, attr.attnum).is_some() {
                    if let Some(expr) = self.catalog.column_default(relation.oid, attr.attnum) {
                        data
                            .column_defaults
                            .entry((relation.oid.value(), attr.attnum))
                            .or_insert(expr);
                    }
                }
            }
        }
        install_catalog_introspect(&self.data_dir, data);
    }

    /// Inserts one row into a system catalog.
    fn insert_system_row(
        &mut self,
        relation_oid: Oid,
        values: &[(&str, Datum)],
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let names: Vec<String> = self
            .catalog
            .relation_by_oid(relation_oid)
            .map_err(catalog_error)?
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let mut row = vec![Datum::Null; names.len()];
        for (name, value) in values {
            if let Some(position) = names.iter().position(|candidate| candidate == name) {
                row[position] = value.clone();
            }
        }
        let table = ensure_storage(
            &mut self.relations,
            &self.data_dir,
            relation_oid,
            AccessMethod::Heap,
        )?;
        let TableStorage::Heap(table) = table else {
            return Err(wrong_storage());
        };
        table
            .insert(HeapTupleHeader::new(xid, command_id), &row)
            .map_err(heap_error)?;
        Ok(())
    }

    /// Marks matching rows of a system catalog deleted.
    fn delete_system_rows(
        &mut self,
        relation_oid: Oid,
        predicate: impl Fn(&[Datum]) -> bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<u64, DbError> {
        let tids = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                relation_oid,
                AccessMethod::Heap,
            )?;
            let TableStorage::Heap(table) = table else {
                return Err(wrong_storage());
            };
            table
                .scan(snapshot, &self.clog, xid)
                .map_err(heap_error)?
                .into_iter()
                .filter(|tuple| predicate(&tuple.values))
                .map(|tuple| tuple.tid)
                .collect::<Vec<_>>()
        };
        let table = ensure_storage(
            &mut self.relations,
            &self.data_dir,
            relation_oid,
            AccessMethod::Heap,
        )?;
        let TableStorage::Heap(table) = table else {
            return Err(wrong_storage());
        };
        let mut removed = 0;
        for tid in tids {
            if table.delete(tid, xid, command_id).map_err(heap_error)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Reads every visible row of a system catalog.
    fn system_rows(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<Vec<Vec<Datum>>, DbError> {
        Ok(self
            .relation_rows_for_index(relation_oid, snapshot, xid)?
            .into_iter()
            .map(|(values, _, _)| values)
            .collect())
    }

    /// Allocates an OID above every row already stored in the replication
    /// catalogs, so OIDs stay unique across restarts without an extra file.
    fn next_replication_oid(
        &mut self,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<Oid, DbError> {
        let mut highest = 0u32;
        for relation in [
            PG_PUBLICATION_RELATION,
            PG_PUBLICATION_REL_RELATION,
            PG_PUBLICATION_NAMESPACE_RELATION,
            PG_SUBSCRIPTION_RELATION,
        ] {
            for row in self.system_rows(relation, snapshot, xid)? {
                if let Some(Datum::Oid(value)) = row.first() {
                    highest = highest.max(*value);
                }
            }
        }
        let candidate = self.catalog.allocate_oid().map_err(catalog_error)?;
        if candidate.value() > highest {
            Ok(candidate)
        } else {
            self.catalog.reserve_oid(Oid::new(highest));
            self.catalog.allocate_oid().map_err(catalog_error)
        }
    }

    /// Finds a `pg_publication` row by name.
    fn publication_row(
        &mut self,
        name: &str,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<Option<Vec<Datum>>, DbError> {
        let position = self.system_column(PG_PUBLICATION_RELATION, "pubname")?;
        Ok(self
            .system_rows(PG_PUBLICATION_RELATION, snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, position) == Some(name)))
    }

    /// Finds a `pg_subscription` row by name.
    fn subscription_row(
        &mut self,
        name: &str,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<Option<Vec<Datum>>, DbError> {
        let position = self.system_column(PG_SUBSCRIPTION_RELATION, "subname")?;
        Ok(self
            .system_rows(PG_SUBSCRIPTION_RELATION, snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, position) == Some(name)))
    }

    /// Resolves a schema name (one identifier, never a relation path).
    fn resolve_schema(&self, name: &ObjectName) -> Result<Oid, DbError> {
        let schema = match name.parts.as_slice() {
            [part] => part.value.as_str(),
            _ => {
                return Err(DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "improper qualified name (too many dotted names)",
                ));
            }
        };
        self.catalog
            .namespace(schema)
            .map(|namespace| namespace.oid)
            .map_err(|_| {
                DbError::new(
                    sqlstate::INVALID_SCHEMA_NAME,
                    format!("schema \"{schema}\" does not exist"),
                )
            })
    }

    fn create_publication(
        &mut self,
        create: &CreatePublicationStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let name = &create.name.value;
        if self.publication_row(name, snapshot, xid)?.is_some() {
            return Err(DbError::new(
                "42710",
                format!("publication \"{name}\" already exists"),
            ));
        }
        let owner = self.role_oid(user);
        let options = PublicationOptions::parse(&create.options)?;
        let mut all_tables = false;
        let mut tables = Vec::new();
        let mut schemas = Vec::new();
        match &create.target {
            Some(PublicationTarget::AllTables) => all_tables = true,
            Some(PublicationTarget::Tables(names)) => {
                for name in names {
                    tables.push(self.publication_relation_oid(name)?);
                }
            }
            Some(PublicationTarget::TablesInSchema(names)) => {
                for name in names {
                    schemas.push(self.resolve_schema(name)?.value());
                }
            }
            None => {}
        }
        let oid = self.next_replication_oid(snapshot, xid)?;
        self.insert_system_row(
            PG_PUBLICATION_RELATION,
            &[
                ("oid", Datum::Oid(oid.value())),
                ("pubname", Datum::Text(name.clone())),
                ("pubowner", Datum::Oid(owner)),
                ("puballtables", Datum::Bool(all_tables)),
                ("pubinsert", Datum::Bool(options.insert)),
                ("pubupdate", Datum::Bool(options.update)),
                ("pubdelete", Datum::Bool(options.delete)),
                ("pubtruncate", Datum::Bool(options.truncate)),
                ("pubviaroot", Datum::Bool(options.via_root)),
            ],
            xid,
            command_id,
        )?;
        for relation in tables {
            let row_oid = self.next_replication_oid(snapshot, xid)?;
            self.insert_publication_relation(row_oid, oid, relation, xid, command_id)?;
        }
        for namespace in schemas {
            let row_oid = self.next_replication_oid(snapshot, xid)?;
            self.insert_system_row(
                PG_PUBLICATION_NAMESPACE_RELATION,
                &[
                    ("oid", Datum::Oid(row_oid.value())),
                    ("pnpubid", Datum::Oid(oid.value())),
                    ("pnnspid", Datum::Oid(namespace)),
                ],
                xid,
                command_id,
            )?;
        }
        Ok(QueryResult::command("CREATE PUBLICATION"))
    }

    fn role_oid(&self, user: &str) -> u32 {
        self.catalog
            .role(user)
            .map(|role| role.oid.value())
            .unwrap_or(BOOTSTRAP_SUPERUSER.value())
    }

    fn publication_relation_oid(&self, name: &ObjectName) -> Result<u32, DbError> {
        let relation = self.resolve_relation(name)?;
        match relation.relkind {
            RelKind::Table | RelKind::PartitionedTable => Ok(relation.oid.value()),
            kind => {
                let display = name
                    .parts
                    .last()
                    .map(|part| part.value.as_str())
                    .unwrap_or("");
                Err(DbError::new(
                    "22023",
                    format!("cannot add relation \"{display}\" to publication"),
                )
                .with_detail(format!(
                    "This operation is not supported for {}s.",
                    relation_kind_name(kind)
                )))
            }
        }
    }

    fn insert_publication_relation(
        &mut self,
        oid: Oid,
        publication: Oid,
        relation: u32,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        self.insert_system_row(
            PG_PUBLICATION_REL_RELATION,
            &[
                ("oid", Datum::Oid(oid.value())),
                ("prpubid", Datum::Oid(publication.value())),
                ("prrelid", Datum::Oid(relation)),
            ],
            xid,
            command_id,
        )
    }

    fn alter_publication(
        &mut self,
        alter: &AlterPublicationStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let name = &alter.name.value;
        let row = self.publication_row(name, snapshot, xid)?.ok_or_else(|| {
            DbError::new("42704", format!("publication \"{name}\" does not exist"))
        })?;
        let oid_pos = self.system_column(PG_PUBLICATION_RELATION, "oid")?;
        let all_pos = self.system_column(PG_PUBLICATION_RELATION, "puballtables")?;
        let publication_oid = row_oid(&row, oid_pos)
            .ok_or_else(|| DbError::new(sqlstate::INTERNAL_ERROR, "publication row has no oid"))?;
        let all_tables = row_bool(&row, all_pos).unwrap_or(false);
        match &alter.action {
            AlterPublicationAction::AddTables(names)
            | AlterPublicationAction::SetTables(names)
            | AlterPublicationAction::DropTables(names) => {
                if all_tables {
                    return Err(DbError::new(
                        "55000",
                        format!("publication \"{name}\" is defined as FOR ALL TABLES"),
                    )
                    .with_detail(
                        "Tables cannot be added to or dropped from FOR ALL TABLES publications.",
                    ));
                }
                let set = matches!(&alter.action, AlterPublicationAction::SetTables(_));
                let drop = matches!(&alter.action, AlterPublicationAction::DropTables(_));
                if set {
                    self.delete_publication_members(publication_oid, snapshot, xid, command_id)?;
                }
                for relation_name in names {
                    let relation = self.publication_relation_oid(relation_name)?;
                    let present =
                        self.publication_has_relation(publication_oid, relation, snapshot, xid)?;
                    if drop {
                        if !present {
                            let display = relation_name
                                .parts
                                .last()
                                .map(|part| part.value.as_str())
                                .unwrap_or("");
                            return Err(DbError::new(
                                "42704",
                                format!(
                                    "relation \"{display}\" is not part of publication \"{name}\""
                                ),
                            ));
                        }
                        self.delete_publication_relation(
                            publication_oid,
                            relation,
                            snapshot,
                            xid,
                            command_id,
                        )?;
                    } else if !present {
                        let row_oid = self.next_replication_oid(snapshot, xid)?;
                        self.insert_publication_relation(
                            row_oid,
                            Oid::new(publication_oid),
                            relation,
                            xid,
                            command_id,
                        )?;
                    }
                }
            }
            AlterPublicationAction::AddTablesInSchema(names)
            | AlterPublicationAction::SetTablesInSchema(names)
            | AlterPublicationAction::DropTablesInSchema(names) => {
                if all_tables {
                    return Err(DbError::new(
                        "55000",
                        format!("publication \"{name}\" is defined as FOR ALL TABLES"),
                    )
                    .with_detail(
                        "Tables cannot be added to or dropped from FOR ALL TABLES publications.",
                    ));
                }
                let set = matches!(&alter.action, AlterPublicationAction::SetTablesInSchema(_));
                let drop = matches!(&alter.action, AlterPublicationAction::DropTablesInSchema(_));
                if set {
                    self.delete_publication_members(publication_oid, snapshot, xid, command_id)?;
                }
                for schema_name in names {
                    let namespace = self.resolve_schema(schema_name)?.value();
                    let present =
                        self.publication_has_namespace(publication_oid, namespace, snapshot, xid)?;
                    if drop {
                        if !present {
                            return Err(DbError::new(
                                "42704",
                                format!(
                                    "schema \"{}\" is not part of publication \"{name}\"",
                                    schema_name.parts[0].value
                                ),
                            ));
                        }
                        self.delete_publication_namespace(
                            publication_oid,
                            namespace,
                            snapshot,
                            xid,
                            command_id,
                        )?;
                    } else if !present {
                        let row_oid = self.next_replication_oid(snapshot, xid)?;
                        self.insert_system_row(
                            PG_PUBLICATION_NAMESPACE_RELATION,
                            &[
                                ("oid", Datum::Oid(row_oid.value())),
                                ("pnpubid", Datum::Oid(publication_oid)),
                                ("pnnspid", Datum::Oid(namespace)),
                            ],
                            xid,
                            command_id,
                        )?;
                    }
                }
            }
            AlterPublicationAction::SetOptions(options) => {
                let mut updated = row.clone();
                let parsed = PublicationOptions::parse(options)?;
                for (column, value) in [
                    ("pubinsert", parsed.insert),
                    ("pubupdate", parsed.update),
                    ("pubdelete", parsed.delete),
                    ("pubtruncate", parsed.truncate),
                    ("pubviaroot", parsed.via_root),
                ] {
                    let position = self.system_column(PG_PUBLICATION_RELATION, column)?;
                    updated[position] = Datum::Bool(value);
                }
                self.replace_system_row(PG_PUBLICATION_RELATION, &row, &updated, xid, command_id)?;
            }
            AlterPublicationAction::RenameTo(new_name) => {
                let mut updated = row.clone();
                let position = self.system_column(PG_PUBLICATION_RELATION, "pubname")?;
                updated[position] = Datum::Text(new_name.value.clone());
                self.replace_system_row(PG_PUBLICATION_RELATION, &row, &updated, xid, command_id)?;
            }
            AlterPublicationAction::OwnerTo(role) => {
                let owner = self.role_oid(&role.value);
                let mut updated = row.clone();
                let position = self.system_column(PG_PUBLICATION_RELATION, "pubowner")?;
                updated[position] = Datum::Oid(owner);
                self.replace_system_row(PG_PUBLICATION_RELATION, &row, &updated, xid, command_id)?;
            }
        }
        Ok(QueryResult::command("ALTER PUBLICATION"))
    }

    fn publication_has_relation(
        &mut self,
        publication: u32,
        relation: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<bool, DbError> {
        let pub_pos = self.system_column(PG_PUBLICATION_REL_RELATION, "prpubid")?;
        let rel_pos = self.system_column(PG_PUBLICATION_REL_RELATION, "prrelid")?;
        Ok(self
            .system_rows(PG_PUBLICATION_REL_RELATION, snapshot, xid)?
            .iter()
            .any(|row| {
                row_oid(row, pub_pos) == Some(publication)
                    && row_oid(row, rel_pos) == Some(relation)
            }))
    }

    fn publication_has_namespace(
        &mut self,
        publication: u32,
        namespace: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<bool, DbError> {
        let pub_pos = self.system_column(PG_PUBLICATION_NAMESPACE_RELATION, "pnpubid")?;
        let ns_pos = self.system_column(PG_PUBLICATION_NAMESPACE_RELATION, "pnnspid")?;
        Ok(self
            .system_rows(PG_PUBLICATION_NAMESPACE_RELATION, snapshot, xid)?
            .iter()
            .any(|row| {
                row_oid(row, pub_pos) == Some(publication)
                    && row_oid(row, ns_pos) == Some(namespace)
            }))
    }

    fn delete_publication_members(
        &mut self,
        publication: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let pub_pos = self.system_column(PG_PUBLICATION_REL_RELATION, "prpubid")?;
        self.delete_system_rows(
            PG_PUBLICATION_REL_RELATION,
            |row| row_oid(row, pub_pos) == Some(publication),
            snapshot,
            xid,
            command_id,
        )?;
        let pub_pos = self.system_column(PG_PUBLICATION_NAMESPACE_RELATION, "pnpubid")?;
        self.delete_system_rows(
            PG_PUBLICATION_NAMESPACE_RELATION,
            |row| row_oid(row, pub_pos) == Some(publication),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    fn delete_publication_relation(
        &mut self,
        publication: u32,
        relation: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let pub_pos = self.system_column(PG_PUBLICATION_REL_RELATION, "prpubid")?;
        let rel_pos = self.system_column(PG_PUBLICATION_REL_RELATION, "prrelid")?;
        self.delete_system_rows(
            PG_PUBLICATION_REL_RELATION,
            |row| {
                row_oid(row, pub_pos) == Some(publication)
                    && row_oid(row, rel_pos) == Some(relation)
            },
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    fn delete_publication_namespace(
        &mut self,
        publication: u32,
        namespace: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let pub_pos = self.system_column(PG_PUBLICATION_NAMESPACE_RELATION, "pnpubid")?;
        let ns_pos = self.system_column(PG_PUBLICATION_NAMESPACE_RELATION, "pnnspid")?;
        self.delete_system_rows(
            PG_PUBLICATION_NAMESPACE_RELATION,
            |row| {
                row_oid(row, pub_pos) == Some(publication)
                    && row_oid(row, ns_pos) == Some(namespace)
            },
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    /// Marks the old row deleted and inserts its replacement in one command.
    fn replace_system_row(
        &mut self,
        relation: Oid,
        old: &[Datum],
        new: &[Datum],
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let key = old.first().cloned().unwrap_or(Datum::Null);
        self.delete_system_rows(
            relation,
            |row| row.first() == Some(&key),
            &self.current_snapshot(command_id),
            xid,
            command_id,
        )?;
        let names: Vec<String> = self
            .catalog
            .relation_by_oid(relation)
            .map_err(catalog_error)?
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let values: Vec<(&str, Datum)> = names
            .iter()
            .zip(new.iter())
            .filter(|(_, value)| !matches!(value, Datum::Null))
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        self.insert_system_row(relation, &values, xid, command_id)
    }

    fn current_snapshot(&self, command_id: CommandId) -> Snapshot {
        self.snapshot(command_id)
    }

    fn create_subscription(
        &mut self,
        create: &CreateSubscriptionStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
        database: &str,
    ) -> Result<QueryResult, DbError> {
        let name = &create.name.value;
        if self.subscription_row(name, snapshot, xid)?.is_some() {
            return Err(DbError::new(
                "42710",
                format!("subscription \"{name}\" already exists"),
            ));
        }
        let owner = self.role_oid(user);
        let database_oid = self
            .catalog
            .database(database)
            .map(|entry| entry.oid.value())
            .unwrap_or(0);
        let options = SubscriptionOptions::parse(&create.options)?;
        let publications = create
            .publications
            .iter()
            .map(|publication| publication.value.clone())
            .collect::<Vec<_>>();
        let oid = self.next_replication_oid(snapshot, xid)?;
        self.insert_system_row(
            PG_SUBSCRIPTION_RELATION,
            &[
                ("oid", Datum::Oid(oid.value())),
                ("subdbid", Datum::Oid(database_oid)),
                ("subname", Datum::Text(name.clone())),
                ("subowner", Datum::Oid(owner)),
                ("subenabled", Datum::Bool(options.enabled)),
                ("subconninfo", Datum::Text(create.connection.clone())),
                ("subslotname", Datum::Text(options.slot_name)),
                ("subsynccommit", Datum::Text(options.synchronous_commit)),
                (
                    "subpublications",
                    Datum::Text(format_publication_array(&publications)),
                ),
            ],
            xid,
            command_id,
        )?;
        Ok(QueryResult::command("CREATE SUBSCRIPTION"))
    }

    fn alter_subscription(
        &mut self,
        alter: &AlterSubscriptionStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let name = &alter.name.value;
        let row = self.subscription_row(name, snapshot, xid)?.ok_or_else(|| {
            DbError::new("42704", format!("subscription \"{name}\" does not exist"))
        })?;
        let mut updated = row.clone();
        match &alter.action {
            AlterSubscriptionAction::Enable | AlterSubscriptionAction::Disable => {
                let position = self.system_column(PG_SUBSCRIPTION_RELATION, "subenabled")?;
                updated[position] =
                    Datum::Bool(matches!(alter.action, AlterSubscriptionAction::Enable));
            }
            AlterSubscriptionAction::Connection(connection) => {
                let position = self.system_column(PG_SUBSCRIPTION_RELATION, "subconninfo")?;
                updated[position] = Datum::Text(connection.clone());
            }
            AlterSubscriptionAction::SetPublication(publications)
            | AlterSubscriptionAction::AddPublication(publications)
            | AlterSubscriptionAction::DropPublication(publications) => {
                let position = self.system_column(PG_SUBSCRIPTION_RELATION, "subpublications")?;
                let mut current = parse_publication_array(row_text(&row, position).unwrap_or("{}"));
                match &alter.action {
                    AlterSubscriptionAction::SetPublication(_) => {
                        current = publications
                            .iter()
                            .map(|publication| publication.value.clone())
                            .collect();
                    }
                    AlterSubscriptionAction::AddPublication(_) => {
                        for publication in publications {
                            if !current.contains(&publication.value) {
                                current.push(publication.value.clone());
                            }
                        }
                    }
                    AlterSubscriptionAction::DropPublication(_) => {
                        current.retain(|existing| {
                            !publications
                                .iter()
                                .any(|publication| &publication.value == existing)
                        });
                    }
                    _ => {}
                }
                updated[position] = Datum::Text(format_publication_array(&current));
            }
            AlterSubscriptionAction::RenameTo(new_name) => {
                let position = self.system_column(PG_SUBSCRIPTION_RELATION, "subname")?;
                updated[position] = Datum::Text(new_name.value.clone());
            }
            AlterSubscriptionAction::RefreshPublication
            | AlterSubscriptionAction::SetOptions(_) => {}
        }
        self.replace_system_row(PG_SUBSCRIPTION_RELATION, &row, &updated, xid, command_id)?;
        Ok(QueryResult::command("ALTER SUBSCRIPTION"))
    }

    /// Returns the position of a column in a system relation.
    fn system_column(&self, relation_oid: Oid, name: &str) -> Result<usize, DbError> {
        self.catalog
            .relation_by_oid(relation_oid)
            .map_err(catalog_error)?
            .visible_attributes()
            .position(|attribute| attribute.name == name)
            .ok_or_else(|| {
                DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    format!("system relation has no column {name}"),
                )
            })
    }

    /// Writes the `pg_class` and `pg_attribute` rows of a relation.
    fn write_relation_rows(
        &mut self,
        oid: Oid,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        self.insert_class_row(&relation, xid, command_id)?;
        for (sequence, parent) in relation.parents.iter().enumerate() {
            self.insert_system_row(
                rusty_catalog::PG_INHERITS_RELATION,
                &[
                    ("inhrelid", Datum::Oid(oid.value())),
                    ("inhparent", Datum::Oid(parent.value())),
                    (
                        "inhseqno",
                        Datum::Int4(i32::try_from(sequence + 1).unwrap_or(i32::MAX)),
                    ),
                ],
                xid,
                command_id,
            )?;
        }
        if let Some(key) = &relation.partition_key {
            self.insert_system_row(
                rusty_catalog::PG_PARTITIONED_TABLE_RELATION,
                &[
                    ("partrelid", Datum::Oid(oid.value())),
                    ("partstrat", Datum::Text(key.strategy.code().to_string())),
                    (
                        "partnatts",
                        Datum::Int2(i16::try_from(key.columns.len()).unwrap_or(i16::MAX)),
                    ),
                ],
                xid,
                command_id,
            )?;
        }
        for attribute in relation.visible_attributes() {
            self.insert_attribute_row(oid, attribute, xid, command_id)?;
        }
        Ok(())
    }

    /// Writes the `pg_class`, `pg_index` and `pg_attribute` rows of an index.
    fn write_index_rows(
        &mut self,
        index_oid: Oid,
        table_oid: Oid,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let (name, namespace, access_method, unique, columns, expressions, predicate) = {
            let index = self.indexes.get(&index_oid.value()).ok_or_else(|| {
                DbError::new(sqlstate::INTERNAL_ERROR, "index metadata is missing")
            })?;
            (
                index.entry.name.clone(),
                index.entry.namespace,
                index.entry.access_method,
                index.entry.unique,
                index.entry.columns.clone(),
                index.entry.expressions.clone(),
                index.entry.predicate.clone(),
            )
        };
        let table = self
            .catalog
            .relation_by_oid(table_oid)
            .map_err(catalog_error)?
            .clone();
        let mut expression_index = 0;
        let mut resolved: Vec<(String, u32)> = Vec::with_capacity(columns.len());
        for attnum in &columns {
            if *attnum == 0 {
                let _ = expressions.get(expression_index);
                expression_index += 1;
                resolved.push((format!("expr{expression_index}"), oid::OID_TEXT));
            } else {
                let attribute = table.attribute_by_number(*attnum).map_err(catalog_error)?;
                resolved.push((attribute.name.clone(), attribute.type_oid.value()));
            }
        }
        let relnatts = i16::try_from(columns.len()).unwrap_or(i16::MAX);
        self.insert_system_row(
            PG_CLASS_RELATION,
            &[
                ("oid", Datum::Oid(index_oid.value())),
                ("relname", Datum::Text(name.clone())),
                ("relnamespace", Datum::Oid(namespace.value())),
                ("relkind", Datum::Text("i".to_owned())),
                ("relowner", Datum::Oid(table.owner.value())),
                ("relam", Datum::Oid(access_method.value())),
                ("relfilenode", Datum::Oid(index_oid.value())),
                ("relpersistence", Datum::Text("p".to_owned())),
                ("relnatts", Datum::Int2(relnatts)),
            ],
            xid,
            command_id,
        )?;
        let indexprs = if expressions.is_empty() {
            Datum::Null
        } else {
            Datum::Text(expressions.join(", "))
        };
        self.insert_system_row(
            PG_INDEX_RELATION,
            &[
                ("indexrelid", Datum::Oid(index_oid.value())),
                ("indexname", Datum::Text(name)),
                ("indexnamespace", Datum::Oid(namespace.value())),
                ("indrelid", Datum::Oid(table_oid.value())),
                ("indam", Datum::Oid(access_method.value())),
                ("indisunique", Datum::Bool(unique)),
                ("indisprimary", Datum::Bool(false)),
                (
                    "indkey",
                    Datum::Text(
                        columns
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                ),
                ("indexprs", indexprs),
                ("indpred", predicate.map_or(Datum::Null, Datum::Text)),
                ("indisclustered", Datum::Bool(false)),
                ("indisvalid", Datum::Bool(true)),
            ],
            xid,
            command_id,
        )?;
        for (position, (column, type_oid)) in resolved.into_iter().enumerate() {
            self.insert_system_row(
                PG_ATTRIBUTE_RELATION,
                &[
                    ("attrelid", Datum::Oid(index_oid.value())),
                    ("attname", Datum::Text(column)),
                    ("atttypid", Datum::Oid(type_oid)),
                    ("attnum", Datum::Int2((position + 1) as i16)),
                    ("atttypmod", Datum::Int4(-1)),
                    ("attnotnull", Datum::Bool(false)),
                    ("attisdropped", Datum::Bool(false)),
                    ("atthasdef", Datum::Bool(false)),
                ],
                xid,
                command_id,
            )?;
        }
        Ok(())
    }

    /// Removes the system catalog rows of a dropped index.
    fn remove_index_rows(
        &mut self,
        index_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let raw = index_oid.value();
        let index_rel = self.system_column(PG_INDEX_RELATION, "indexrelid")?;
        self.delete_system_rows(
            PG_INDEX_RELATION,
            |row| row.get(index_rel) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        let class_oid = self.system_column(PG_CLASS_RELATION, "oid")?;
        self.delete_system_rows(
            PG_CLASS_RELATION,
            |row| row.get(class_oid) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        let attrelid = self.system_column(PG_ATTRIBUTE_RELATION, "attrelid")?;
        self.delete_system_rows(
            PG_ATTRIBUTE_RELATION,
            |row| row.get(attrelid) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    /// Plans a statement with the session's indexes visible to the planner.
    fn plan(&self, statement: &Statement, session_id: i32) -> Result<Plan, DbError> {
        let expanded = self.expand_statement_views(statement)?;
        let mut rewritten = self.rewrite_introspection_statement(&expanded);
        crate::srf_target::rewrite_statement(&mut rewritten)?;
        let statement = &rewritten;
        let registry = self.index_registry();
        let mut catalog = self.catalog.clone();
        for relation in self.pending_relations.keys() {
            let oid = Oid::new(*relation);
            if !self.relation_visible(oid) {
                let _ = catalog.drop_relation(oid);
            }
        }
        if let Some(namespace) = self.temp_namespaces.get(&session_id) {
            let mut path = vec![namespace.clone()];
            path.extend(catalog.search_path().to_vec());
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            catalog.set_search_path(&path).map_err(catalog_error)?;
        }
        apply_type_metadata_to_catalog(&mut catalog, &self.ddl);
        let query = analyze(&catalog, statement).map_err(planner_error)?;
        Planner::with_indexes(&catalog, &registry)
            .plan(&query)
            .map_err(planner_error)
    }

    fn rewrite_introspection_statement(&self, statement: &Statement) -> Statement {
        let mut statement = statement.clone();
        self.rewrite_introspection_in_statement(&mut statement);
        statement
    }

    fn rewrite_introspection_in_statement(&self, statement: &mut Statement) {
        if let Statement::Select(select) = statement {
            self.rewrite_introspection_in_select(select);
        }
    }

    fn rewrite_introspection_in_select(&self, select: &mut rusty_sql::ast::SelectStmt) {
        if let rusty_sql::ast::SelectBody::Simple(simple) = &mut select.body {
            for target in &mut simple.targets {
                if let rusty_sql::ast::SelectItemKind::Expr(expr) = &mut target.kind {
                    self.rewrite_introspection_expr(expr);
                }
            }
            if let Some(expr) = &mut simple.selection {
                self.rewrite_introspection_expr(expr);
            }
            if let Some(expr) = &mut simple.having {
                self.rewrite_introspection_expr(expr);
            }
        }
    }

    fn rewrite_introspection_expr(&self, expr: &mut Expr) {
        // Recurse into common wrappers.
        match &mut expr.kind {
            ExprKind::Function(call) => {
                for arg in &mut call.args {
                    let rusty_sql::ast::FunctionArg::Expr(arg_expr) = arg;
                    self.rewrite_introspection_expr(arg_expr);
                }
                let name = call
                    .name
                    .parts
                    .last()
                    .map(|ident| ident.value.to_ascii_lowercase())
                    .unwrap_or_default();
                if let Some(replacement) = self.eval_introspection_call(&name, &call.args) {
                    expr.kind = replacement;
                }
                return;
            }
            ExprKind::Binary { left, right, .. } => {
                self.rewrite_introspection_expr(left);
                self.rewrite_introspection_expr(right);
            }
            ExprKind::Unary { expr: inner, .. } => {
                self.rewrite_introspection_expr(inner);
            }
            ExprKind::Cast { expr: inner, .. } => {
                self.rewrite_introspection_expr(inner);
            }
            ExprKind::IsNull { expr: inner, .. } | ExprKind::IsJson { expr: inner, .. } => {
                self.rewrite_introspection_expr(inner);
            }
            ExprKind::Nested(inner) => {
                self.rewrite_introspection_expr(inner);
            }
            ExprKind::Coalesce(items) => {
                for item in items {
                    self.rewrite_introspection_expr(item);
                }
            }
            ExprKind::Case(case) => {
                if let Some(operand) = &mut case.operand {
                    self.rewrite_introspection_expr(operand);
                }
                for when in &mut case.whens {
                    self.rewrite_introspection_expr(&mut when.condition);
                    self.rewrite_introspection_expr(&mut when.result);
                }
                if let Some(otherwise) = &mut case.else_result {
                    self.rewrite_introspection_expr(otherwise);
                }
            }
            _ => {}
        }
    }

    fn eval_introspection_call(&self, name: &str, args: &[rusty_sql::ast::FunctionArg]) -> Option<ExprKind> {
        match name {
            "pg_get_viewdef" => {
                let oid = self.eval_oid_arg(args.first())?;
                let def = self.ddl.views.get(&oid).map(|v| v.query.clone());
                Some(def.map_or(ExprKind::Literal(rusty_sql::ast::Literal::Null), |s| {
                    ExprKind::Literal(rusty_sql::ast::Literal::String(s))
                }))
            }
            "pg_get_indexdef" => {
                let oid = self.eval_oid_arg(args.first())?;
                let def = self.catalog.indexdef(Oid::new(oid));
                if args.len() >= 3 {
                    let col = self.eval_i16_arg(args.get(1)).unwrap_or(0);
                    if col != 0 {
                        return Some(ExprKind::Literal(rusty_sql::ast::Literal::Null));
                    }
                }
                Some(def.map_or(ExprKind::Literal(rusty_sql::ast::Literal::Null), |s| {
                    ExprKind::Literal(rusty_sql::ast::Literal::String(s))
                }))
            }
            "pg_get_constraintdef" => {
                let oid = self.eval_oid_arg(args.first())?;
                let def = self.catalog.constraintdef(Oid::new(oid));
                Some(def.map_or(ExprKind::Literal(rusty_sql::ast::Literal::Null), |s| {
                    ExprKind::Literal(rusty_sql::ast::Literal::String(s))
                }))
            }
            "pg_get_expr" => {
                // (node, relation_oid [, pretty])
                if args.is_empty() {
                    return Some(ExprKind::Literal(rusty_sql::ast::Literal::Null));
                }
                let node = self.eval_expr_arg(args.first())?;
                let rel_oid = self.eval_oid_arg(args.get(1));
                match node {
                    None => Some(ExprKind::Literal(rusty_sql::ast::Literal::Null)),
                    Some(node) => {
                        if let (Ok(attnum), Some(rel_oid)) = (node.parse::<i16>(), rel_oid) {
                            if let Some(expr) = self.ddl.defaults.get(&(rel_oid, attnum)) {
                                return Some(ExprKind::Literal(rusty_sql::ast::Literal::String(expr.clone())));
                            }
                        }
                        // If we know relation and the text matches a default, return canonical.
                        if let Some(rel_oid) = rel_oid {
                            for ((r, _), expr) in &self.ddl.defaults {
                                if *r == rel_oid && expr == &node {
                                    return Some(ExprKind::Literal(rusty_sql::ast::Literal::String(expr.clone())));
                                }
                            }
                        }
                        // Best effort: return the text itself.
                        if node.is_empty() {
                            Some(ExprKind::Literal(rusty_sql::ast::Literal::Null))
                        } else {
                            Some(ExprKind::Literal(rusty_sql::ast::Literal::String(node)))
                        }
                    }
                }
            }
            _ => None,
        }
    }

    fn eval_expr_arg(&self, arg: Option<&rusty_sql::ast::FunctionArg>) -> Option<Option<String>> {
        let arg = arg?;
        let rusty_sql::ast::FunctionArg::Expr(expr) = arg;
        match &expr.kind {
            ExprKind::Literal(rusty_sql::ast::Literal::Null) => Some(None),
            ExprKind::Literal(rusty_sql::ast::Literal::String(s)) => Some(Some(s.clone())),
            ExprKind::Literal(rusty_sql::ast::Literal::Number(s)) => Some(Some(s.clone())),
            ExprKind::Cast { expr: inner, .. } => match &inner.kind {
                ExprKind::Literal(rusty_sql::ast::Literal::Null) => Some(None),
                ExprKind::Literal(rusty_sql::ast::Literal::String(s)) => Some(Some(s.clone())),
                ExprKind::Literal(rusty_sql::ast::Literal::Number(s)) => Some(Some(s.clone())),
                _ => None,
            },
            _ => None,
        }
    }

    fn eval_oid_arg(&self, arg: Option<&rusty_sql::ast::FunctionArg>) -> Option<u32> {
        let arg = arg?;
        let rusty_sql::ast::FunctionArg::Expr(expr) = arg;
        self.eval_oid_expr(expr)
    }

    fn eval_oid_expr(&self, expr: &Expr) -> Option<u32> {
        match &expr.kind {
            ExprKind::Literal(rusty_sql::ast::Literal::Number(s)) => s.parse::<u32>().ok(),
            ExprKind::Cast { expr: inner, .. } => self.eval_oid_expr(inner),
            ExprKind::Nested(inner) => self.eval_oid_expr(inner),
            ExprKind::Unary { op: rusty_sql::ast::UnaryOp::Minus, expr: _ } => None,
            _ => None,
        }
    }

    fn eval_i16_arg(&self, arg: Option<&rusty_sql::ast::FunctionArg>) -> Option<i16> {
        let arg = arg?;
        let rusty_sql::ast::FunctionArg::Expr(expr) = arg;
        match &expr.kind {
            ExprKind::Literal(rusty_sql::ast::Literal::Number(s)) => s.parse::<i16>().ok(),
            ExprKind::Cast { expr: inner, .. } => match &inner.kind {
                ExprKind::Literal(rusty_sql::ast::Literal::Number(s)) => s.parse::<i16>().ok(),
                _ => None,
            },
            _ => None,
        }
    }

    fn index_registry(&self) -> IndexRegistry {
        let mut registry = IndexRegistry::new();
        for index in self.indexes.values() {
            if let Some(descriptor) =
                rusty_planner::IndexDescriptor::from_entry(&self.catalog, &index.entry)
            {
                registry.add(descriptor);
            }
        }
        registry
    }

    pub(crate) fn resolve_relation(&self, name: &ObjectName) -> Result<&Relation, DbError> {
        match name.parts.len() {
            1 => {
                let relation = self
                    .catalog
                    .relation(&name.parts[0].value)
                    .map_err(|_| undefined_relation(&name.parts[0].value))?;
                if self.relation_visible(relation.oid) {
                    Ok(relation)
                } else {
                    Err(undefined_relation(&name.parts[0].value))
                }
            }
            2 => {
                let namespace = self.catalog.namespace(&name.parts[0].value).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{}\" does not exist", name.parts[0].value),
                    )
                })?;
                let relation = self
                    .catalog
                    .relation_in(namespace.oid, &name.parts[1].value)
                    .map_err(|_| undefined_relation(&name.parts[1].value))?;
                if self.relation_visible(relation.oid) {
                    Ok(relation)
                } else {
                    Err(undefined_relation(&name.parts[1].value))
                }
            }
            _ => Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "improper qualified name (too many dotted names)",
            )),
        }
    }

    /// Whether a relation created by an uncommitted transaction is visible to
    /// the statement currently executing.
    fn relation_visible(&self, oid: Oid) -> bool {
        match self.pending_relations.get(&oid.value()) {
            Some(creating_xid) => {
                *creating_xid == self.current_xid.as_u32()
                    || self.clog.get_status(TransactionId::from_u32(*creating_xid))
                        == TransactionStatus::Committed
            }
            None => true,
        }
    }

    /// Removes relations whose creating transaction is `xid` from the pending
    /// relation set, making them visible.
    fn publish_pending_relations(&mut self, xid: u32) {
        self.pending_relations
            .retain(|_, creating_xid| *creating_xid != xid);
    }

    /// Rejects explicit values supplied for `GENERATED ALWAYS AS IDENTITY`
    /// columns before `DEFAULT` markers are expanded.
    fn check_identity_insert(&self, statement: &Statement) -> Result<(), DbError> {
        let Statement::Insert(insert) = statement else {
            return Ok(());
        };
        let Ok(relation) = self.resolve_relation(&insert.table) else {
            return Ok(());
        };
        let attrs: Vec<&Attribute> = relation.visible_attributes().collect();
        let identity: Vec<&Attribute> = attrs
            .iter()
            .copied()
            .filter(|attribute| {
                self.ddl
                    .identity_columns
                    .get(&(relation.oid.value(), attribute.attnum))
                    == Some(&true)
            })
            .collect();
        if identity.is_empty() {
            return Ok(());
        }
        let reject = |name: &str| {
            Err(DbError::new(
                "428C9",
                format!("cannot insert a non-DEFAULT value into column \"{name}\""),
            ))
        };
        if insert.columns.is_empty() {
            match &insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for (position, attribute) in attrs.iter().enumerate() {
                            if !identity.iter().any(|candidate| candidate.attnum == attribute.attnum) {
                                continue;
                            }
                            if let Some(expr) = row.get(position)
                                && !matches!(expr.kind, ExprKind::Default)
                            {
                                return reject(&attribute.name);
                            }
                        }
                    }
                }
                InsertSource::Select(_) | InsertSource::DefaultValues => {}
            }
        } else {
            let positions: Vec<(usize, &Attribute)> = identity
                .iter()
                .filter_map(|attribute| {
                    insert
                        .columns
                        .iter()
                        .position(|column| column.value == attribute.name)
                        .map(|position| (position, *attribute))
                })
                .collect();
            match &insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for (position, attribute) in &positions {
                            if let Some(expr) = row.get(*position)
                                && !matches!(expr.kind, ExprKind::Default)
                            {
                                return reject(&attribute.name);
                            }
                        }
                    }
                }
                InsertSource::Select(_) => {
                    if let Some((_, attribute)) = positions.first() {
                        return reject(&attribute.name);
                    }
                }
                InsertSource::DefaultValues => {}
            }
        }
        Ok(())
    }

    /// Rejects explicit non-DEFAULT values for generated columns in a
    /// normalized `INSERT`.
    fn check_generated_insert(&self, insert: &rusty_sql::ast::InsertStmt) -> Result<(), DbError> {
        let Ok(relation) = self.resolve_relation(&insert.table) else {
            return Ok(());
        };
        let attrs: Vec<&Attribute> = relation.visible_attributes().collect();
        let generated: Vec<&Attribute> = attrs
            .iter()
            .copied()
            .filter(|attribute| {
                self.ddl
                    .generated_columns
                    .contains_key(&(relation.oid.value(), attribute.attnum))
            })
            .collect();
        if generated.is_empty() {
            return Ok(());
        }
        let reject = |name: &str| {
            Err(DbError::new(
                "428C9",
                format!("cannot insert a non-DEFAULT value into column \"{name}\""),
            ))
        };
        if insert.columns.is_empty() {
            if let InsertSource::Values(rows) = &insert.source {
                for row in rows {
                    for attribute in &generated {
                        let Some(position) = attrs
                            .iter()
                            .position(|candidate| candidate.attnum == attribute.attnum)
                        else {
                            continue;
                        };
                        if let Some(expr) = row.get(position)
                            && !matches!(expr.kind, ExprKind::Default)
                        {
                            return reject(&attribute.name);
                        }
                    }
                }
            }
            return Ok(());
        }
        let positions: Vec<(usize, &Attribute)> = generated
            .iter()
            .filter_map(|attribute| {
                insert
                    .columns
                    .iter()
                    .position(|column| column.value == attribute.name)
                    .map(|position| (position, *attribute))
            })
            .collect();
        if positions.is_empty() {
            return Ok(());
        }
        match &insert.source {
            InsertSource::Values(rows) => {
                for row in rows {
                    for (position, attribute) in &positions {
                        if let Some(expr) = row.get(*position)
                            && !matches!(expr.kind, ExprKind::Default)
                        {
                            return reject(&attribute.name);
                        }
                    }
                }
            }
            InsertSource::Select(_) => {
                if let Some((_, attribute)) = positions.first() {
                    return reject(&attribute.name);
                }
            }
            InsertSource::DefaultValues => {}
        }
        Ok(())
    }

    /// Rejects explicit updates to generated columns and `GENERATED ALWAYS`
    /// identity columns.
    fn check_generated_update(&self, update: &rusty_sql::ast::UpdateStmt) -> Result<(), DbError> {
        let Ok(relation) = self.resolve_relation(&update.table) else {
            return Ok(());
        };
        for assignment in &update.assignments {
            let Some(name) = assignment
                .target
                .last()
                .map(|ident| ident.value.as_str())
            else {
                continue;
            };
            let Ok(attribute) = relation.attribute(name) else {
                continue;
            };
            let generated = self
                .ddl
                .generated_columns
                .contains_key(&(relation.oid.value(), attribute.attnum));
            let always_identity = self
                .ddl
                .identity_columns
                .get(&(relation.oid.value(), attribute.attnum))
                == Some(&true);
            if (generated || always_identity)
                && !matches!(assignment.value.kind, ExprKind::Default)
            {
                return Err(DbError::new(
                    "428C9",
                    format!("column \"{name}\" can only be updated to DEFAULT"),
                ));
            }
        }
        Ok(())
    }

    /// Fills omitted INSERT columns and expands `DEFAULT` markers using the
    /// relation's column defaults (including domain defaults).
    fn normalize_insert(&self, statement: &Statement) -> Result<Statement, DbError> {
        let Statement::Insert(insert) = statement else {
            return Ok(statement.clone());
        };
        let Ok(relation) = self.resolve_relation(&insert.table) else {
            return Ok(statement.clone());
        };
        let attrs: Vec<_> = relation.visible_attributes().cloned().collect();
        let mut insert = insert.clone();
        let relation_oid = relation.oid;
        let default_expr_for = |attr: &Attribute, span| -> Expr {
            if let Some(default) = self.effective_column_default(relation_oid, attr) {
                if let Ok(stmts) = rusty_sql::parse_sql(&format!("SELECT {default}")) {
                    if let Some(Statement::Select(select)) = stmts.into_iter().next() {
                        if let SelectBody::Simple(simple) = select.body {
                            if let Some(item) = simple.targets.into_iter().next() {
                                if let rusty_sql::ast::SelectItemKind::Expr(expr) = item.kind {
                                    return expr;
                                }
                            }
                        }
                    }
                }
            }
            Expr { kind: ExprKind::Default, span }
        };

        if matches!(insert.source, InsertSource::DefaultValues) {
            // Expand DEFAULT VALUES to an explicit row using column defaults.
            insert.columns = attrs
                .iter()
                .map(|attr| rusty_sql::ast::Ident { value: attr.name.clone(), quoted: false, span: insert.span })
                .collect();
            let row: Vec<Expr> = attrs
                .iter()
                .map(|attr| default_expr_for(attr, insert.span))
                .collect();
            insert.source = InsertSource::Values(vec![row]);
        } else if insert.columns.is_empty() {
            if let InsertSource::Values(rows) = &mut insert.source {
                for row in rows.iter_mut() {
                    while row.len() < attrs.len() {
                        let idx = row.len();
                        let attr = &attrs[idx];
                        let span = row.last().map_or(insert.span, |expression| expression.span);
                        row.push(default_expr_for(attr, span));
                    }

                }
                // Expand explicit DEFAULT markers in positional rows.
                for row in rows.iter_mut() {
                    for index in 0..row.len() {
                        let is_default = matches!(row[index].kind, ExprKind::Default);
                        if is_default {
                            if let Some(attr) = attrs.get(index) {
                                let span = row[index].span;
                                row[index] = default_expr_for(attr, span);
                            }
                        }
                    }
                }
            }
        } else if let InsertSource::Values(rows) = &mut insert.source {
            let missing: Vec<Attribute> = attrs
                .iter()
                .filter(|attr| !insert.columns.iter().any(|column| column.value == attr.name))
                .cloned()
                .collect();
            if !missing.is_empty() {
                for attr in &missing {
                    insert.columns.push(rusty_sql::ast::Ident {
                        value: attr.name.clone(),
                        quoted: false,
                        span: insert.span,
                    });
                }
                for row in rows.iter_mut() {
                    for attr in &missing {
                        let span = row.last().map_or(insert.span, |expression| expression.span);
                        row.push(default_expr_for(attr, span));
                    }
                }
            }
            // Expand explicit DEFAULT markers in provided columns.
            for row in rows.iter_mut() {
                for (index, expr) in row.iter_mut().enumerate() {
                    if matches!(expr.kind, ExprKind::Default) {
                        if let Some(column) = insert.columns.get(index) {
                            if let Some(attr) = attrs.iter().find(|attr| attr.name == column.value) {
                                let span = expr.span;
                                *expr = default_expr_for(attr, span);
                            }
                        }
                    }
                }
            }
        }
        Ok(Statement::Insert(insert))
    }

    /// Refuses ad-hoc DML against system catalog relations before analysis.
    fn reject_system_modification(&self, statement: &Statement) -> Result<(), DbError> {
        let name = match statement {
            Statement::Insert(insert) => &insert.table,
            Statement::Update(update) => &update.table,
            Statement::Delete(delete) => &delete.table,
            _ => return Ok(()),
        };
        let oid = match name.parts.len() {
            1 => self
                .catalog
                .relation(&name.parts[0].value)
                .ok()
                .map(|relation| relation.oid),
            _ => self.relation_oid(name).ok(),
        };
        if let Some(oid) = oid
            && let Ok(relation) = self.catalog.relation_by_oid(oid)
            && relation.is_system()
        {
            return Err(DbError::new(
                "42501",
                format!("permission denied for table {}", relation.name),
            ));
        }
        Ok(())
    }

    fn relation_oid(&self, name: &ObjectName) -> Result<Oid, DbError> {
        self.resolve_relation(name).map(|relation| relation.oid)
    }

    fn create_index(
        &mut self,
        create: &CreateIndexStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let method = create
            .method
            .as_ref()
            .map(|method| method.value.to_ascii_lowercase())
            .unwrap_or_else(|| "btree".to_owned());
        let access_method = match method.as_str() {
            "btree" => rusty_catalog::BTREE_AM,
            "hash" => Oid::new(405),
            _ => {
                return Err(DbError::feature_not_supported(&format!(
                    "index method {method}"
                )));
            }
        };

        let relation_oid = self.relation_oid(&create.table)?;
        let relation = self
            .catalog
            .relation_by_oid(relation_oid)
            .map_err(catalog_error)?
            .clone();
        let namespace = relation.namespace;
        let table_name = relation.name.clone();
        let mut attnums = Vec::with_capacity(create.columns.len());
        let mut expressions = Vec::new();
        for column in &create.columns {
            match &column.expr.kind {
                ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
                    let attribute = relation
                        .attribute(&reference.parts[0].value)
                        .map_err(|_| DbError::undefined_column(&reference.parts[0].value))?;
                    attnums.push(attribute.attnum);
                }
                ExprKind::ColumnRef(reference) => {
                    return Err(DbError::undefined_column(
                        &reference
                            .parts
                            .iter()
                            .map(|part| part.value.as_str())
                            .collect::<Vec<_>>()
                            .join("."),
                    ));
                }
                _ => {
                    expressions.push(rusty_sql::deparse_expr(&column.expr));
                    attnums.push(0);
                }
            }
        }
        if attnums.is_empty() {
            return Err(DbError::new(
                "42601",
                "CREATE INDEX requires at least one column",
            ));
        }
        let name = create
            .name
            .as_ref()
            .and_then(|name| name.parts.last())
            .map(|part| part.value.clone())
            .unwrap_or_else(|| {
                let suffix = attnums
                    .iter()
                    .map(|attnum| {
                        if *attnum == 0 {
                            "expr".to_owned()
                        } else {
                            attnum.to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("_");
                format!("{table_name}_{suffix}_idx")
            });
        if self.indexes.values().any(|index| index.entry.name == name) {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE INDEX"));
            }
            return Err(DbError::new(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }
        if self.catalog.relation_in(namespace, &name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE INDEX"));
            }
            return Err(DbError::new(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }

        let index_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut entry = IndexEntry::new(index_oid, &name, namespace, relation_oid, access_method)
            .map_err(catalog_error)?
            .with_unique(create.unique)
            .with_columns(attnums.clone());
        for expression in &expressions {
            entry = entry.with_expression(expression.clone());
        }
        if let Some(where_clause) = &create.where_clause {
            entry = entry.with_predicate(rusty_sql::deparse_expr(where_clause));
        }

        let path = index_path(&self.data_dir, index_oid.value());
        let btree = BTreeIndex::create(&path, create.unique).map_err(index_error)?;
        let mut storage = IndexStorage::from_entry(entry, btree, &self.catalog);

        let rows = self.relation_rows_for_index(relation_oid, snapshot, xid)?;
        for (values, tid, xmin) in rows {
            if !index_row_matches(&storage, &values)? {
                continue;
            }
            let key = index_key(&storage, &values)?;
            if create.unique {
                for existing in &storage.rows {
                    if existing.key == key
                        && self.clog.get_status(existing.xmin) != TransactionStatus::Aborted
                    {
                        let _ = fs::remove_file(&path);
                        return Err(unique_violation(&storage.entry.name));
                    }
                }
            }
            storage.insert(key, tid, xmin)?;
        }
        self.catalog
            .add_index(storage.entry.clone())
            .map_err(catalog_error)?;
        self.indexes.insert(index_oid.value(), storage);
        let schema_name = self
            .catalog
            .namespace_by_oid(namespace)
            .map_or_else(|_| "public".to_owned(), |entry| entry.name.clone());
        self.stats.register_relation(
            index_oid.value(),
            &name,
            &schema_name,
            true,
            false,
            Some(relation_oid.value()),
        );
        self.persist_relations()?;
        self.write_index_rows(index_oid, relation_oid, xid, command_id)?;
        Ok(QueryResult::command("CREATE INDEX"))
    }

    /// Rebuilds the in-memory catalog, optionally renaming or removing
    /// relations. Indexes in `excluded_indexes` are left out.
    fn rebuild_catalog(
        &mut self,
        mut transform: impl FnMut(&mut Relation) -> bool,
        excluded_indexes: &BTreeSet<u32>,
    ) -> Result<(), DbError> {
        let target = {
            let source = &self.catalog;
            let mut target = Catalog::new();
            for namespace in source.namespaces() {
                target
                    .add_namespace(namespace.clone())
                    .map_err(catalog_error)?;
            }
            for role in source.roles() {
                target.add_role(role.clone()).map_err(catalog_error)?;
            }
            for database in source.databases() {
                target
                    .add_database(database.clone())
                    .map_err(catalog_error)?;
            }
            for entry in source.types() {
                target.add_type(entry.clone()).map_err(catalog_error)?;
            }
            let mut kept = Vec::new();
            for relation in source.relations() {
                let mut relation = relation.clone();
                if transform(&mut relation) {
                    kept.push(relation.oid);
                    target.add_relation(relation).map_err(catalog_error)?;
                }
            }
            for function in source.functions() {
                target
                    .add_function(function.clone())
                    .map_err(catalog_error)?;
            }
            for membership in source.auth_members() {
                target
                    .add_auth_member(membership.clone())
                    .map_err(catalog_error)?;
            }
            for row in source.aux_rows_all() {
                target.add_aux_row(row.clone()).map_err(catalog_error)?;
            }
            for dependency in source.dependency_rows() {
                target.add_dependency(*dependency).map_err(catalog_error)?;
            }
            for relation in kept {
                for index in source.indexes_on(relation) {
                    if !excluded_indexes.contains(&index.oid.value()) {
                        target.add_index(index.clone()).map_err(catalog_error)?;
                    }
                }
                for constraint in source.constraints_on(relation) {
                    target
                        .add_constraint(constraint.clone())
                        .map_err(catalog_error)?;
                }
            }
            let search_path: Vec<String> = source.search_path().to_vec();
            let search_path: Vec<&str> = search_path.iter().map(String::as_str).collect();
            target
                .set_search_path(&search_path)
                .map_err(catalog_error)?;
            target
        };
        self.catalog = target;
        Ok(())
    }

    /// Deletes the system catalog rows of a relation.
    fn remove_relation_rows(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let raw = relation_oid.value();
        let class_oid = self.system_column(PG_CLASS_RELATION, "oid")?;
        self.delete_system_rows(
            PG_CLASS_RELATION,
            |row| row.get(class_oid) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        let attrelid = self.system_column(PG_ATTRIBUTE_RELATION, "attrelid")?;
        self.delete_system_rows(
            PG_ATTRIBUTE_RELATION,
            |row| row.get(attrelid) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    fn drop_temporary(&mut self, session_id: i32) -> Result<(), DbError> {
        self.sequence_sessions.remove(&session_id);
        let Some(oids) = self.temporary.remove(&session_id) else {
            return Ok(());
        };
        self.temp_namespaces.remove(&session_id);
        for oid in &oids {
            self.temp_on_commit.remove(oid);
            self.temp_create_xids.remove(oid);
        }
        let xid = self.assign_xid()?;
        let snapshot = Snapshot::new(self.next_xid, self.next_xid, Vec::new(), CommandId::MAX);
        let mut excluded_indexes = BTreeSet::new();
        for oid in &oids {
            let relation_oid = Oid::new(*oid);
            let index_oids: Vec<u32> = self
                .indexes
                .values()
                .filter(|index| index.entry.relation == relation_oid)
                .map(|index| index.entry.oid.value())
                .collect();
            for index_oid in index_oids {
                self.indexes.remove(&index_oid);
                let _ = fs::remove_file(index_path(&self.data_dir, index_oid));
                self.remove_index_rows(Oid::new(index_oid), &snapshot, xid, CommandId::MAX)?;
                excluded_indexes.insert(index_oid);
            }
            let constraint_oids: Vec<Oid> = self
                .catalog
                .constraints_on(relation_oid)
                .map(|constraint| constraint.oid)
                .collect();
            for constraint_oid in constraint_oids {
                self.remove_constraint_rows(constraint_oid, &snapshot, xid, CommandId::MAX)?;
            }
            self.remove_relation_rows(relation_oid, &snapshot, xid, CommandId::MAX)?;
            if let Some(storage) = self.relations.remove(oid) {
                match storage {
                    TableStorage::Heap(_) => {
                        let path = relation_path(&self.data_dir, *oid);
                        let _ = fs::remove_file(&path);
                        for suffix in [".fsm", ".vm", ".toast"] {
                            let _ = fs::remove_file(format!("{}{suffix}", path.display()));
                        }
                    }
                    TableStorage::Columnar(_) => {
                        let _ = fs::remove_dir_all(columnar_path(&self.data_dir, *oid));
                    }
                }
            }
        }
        self.rebuild_catalog(
            |relation| !oids.contains(&relation.oid.value()),
            &excluded_indexes,
        )?;
        self.ddl
            .table_checks
            .retain(|_, check| !oids.contains(&check.relation));
        self.ddl.foreign_keys.retain(|_, foreign_key| {
            !oids.contains(&foreign_key.relation)
                && !oids.contains(&foreign_key.referenced_relation)
        });
        self.clog
            .set_status(xid, TransactionStatus::Committed)
            .map_err(mvcc_error)?;
        self.active.remove(&xid.as_u32());
        self.persist_relations()?;
        self.persist_ddl()?;
        Ok(())
    }

    fn target_relation_oids(
        &self,
        tables: &[rusty_sql::ast::VacuumRelation],
    ) -> Result<Vec<Oid>, DbError> {
        if tables.is_empty() {
            return Ok(self
                .relations
                .keys()
                .filter_map(|oid| self.catalog.relation_by_oid(Oid::new(*oid)).ok())
                .filter(|relation| !relation.is_system())
                .map(|relation| relation.oid)
                .collect());
        }
        tables
            .iter()
            .map(|relation| {
                self.resolve_relation(&relation.table)
                    .map(|relation| relation.oid)
            })
            .collect()
    }

    fn lock_table(&self, lock: &LockStmt) -> Result<QueryResult, DbError> {
        for name in &lock.tables {
            // Validate relation exists (42P01 if missing) per LOCK TABLE semantics.
            self.resolve_relation(name)?;
        }
        Ok(QueryResult::command("LOCK TABLE"))
    }

    fn truncate(
        &mut self,
        truncate: &TruncateStmt,
        _snapshot: &Snapshot,
        _xid: TransactionId,
        _command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let mut targets: Vec<Oid> = Vec::new();
        let mut seen: BTreeSet<u32> = BTreeSet::new();

        for name in &truncate.tables {
            let relation = match self.resolve_relation(name) {
                Ok(relation) => relation.clone(),
                Err(err) if truncate.if_exists && err.code == "42P01" => continue,
                Err(err) => return Err(err),
            };
            match relation.relkind {
                rusty_catalog::RelKind::Table => {}
                rusty_catalog::RelKind::View => {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", relation.name),
                    ));
                }
                rusty_catalog::RelKind::MaterializedView => {
                    return Err(DbError::new(
                        "42809",
                        format!(
                            "cannot truncate a materialized view \"{}\"",
                            relation.name
                        ),
                    ));
                }
                rusty_catalog::RelKind::Sequence => {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", relation.name),
                    ));
                }
                rusty_catalog::RelKind::Index
                | rusty_catalog::RelKind::PartitionedIndex => {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", relation.name),
                    ));
                }
                _ => {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", relation.name),
                    ));
                }
            }
            if relation.is_system() {
                return Err(DbError::new(
                    "42501",
                    format!("permission denied for table {}", relation.name),
                ));
            }
            if seen.insert(relation.oid.value()) {
                targets.push(relation.oid);
            }
        }

        // Expand CASCADE dependencies and enforce RESTRICT.
        let mut target_set: BTreeSet<u32> = targets.iter().map(|oid| oid.value()).collect();
        if truncate.cascade {
            let mut changed = true;
            while changed {
                changed = false;
                let referencing: Vec<u32> = self
                    .catalog
                    .constraints()
                    .filter(|constraint| {
                        constraint.kind == rusty_catalog::ConstraintKind::ForeignKey
                            && constraint.referenced_relation != Oid::INVALID
                            && target_set.contains(&constraint.referenced_relation.value())
                            && !target_set.contains(&constraint.relation.value())
                    })
                    .map(|constraint| constraint.relation.value())
                    .collect();
                for oid in referencing {
                    if target_set.insert(oid) {
                        let relation = self
                            .catalog
                            .relation_by_oid(Oid::new(oid))
                            .map_err(catalog_error)?
                            .clone();
                        if relation.relkind != rusty_catalog::RelKind::Table {
                            return Err(DbError::new(
                                "42809",
                                format!("\"{}\" is not a table", relation.name),
                            ));
                        }
                        if relation.is_system() {
                            return Err(DbError::new(
                                "42501",
                                format!("permission denied for table {}", relation.name),
                            ));
                        }
                        targets.push(Oid::new(oid));
                        changed = true;
                    }
                }
            }
        } else {
            for constraint in self.catalog.constraints() {
                if constraint.kind != rusty_catalog::ConstraintKind::ForeignKey {
                    continue;
                }
                let referenced = constraint.referenced_relation.value();
                let referencing = constraint.relation.value();
                if target_set.contains(&referenced) && !target_set.contains(&referencing) {
                    let referencing_name = self
                        .catalog
                        .relation_by_oid(Oid::new(referencing))
                        .map(|relation| relation.name.clone())
                        .unwrap_or_else(|_| format!("<oid {referencing}>"));
                    let referenced_name = self
                        .catalog
                        .relation_by_oid(Oid::new(referenced))
                        .map(|relation| relation.name.clone())
                        .unwrap_or_else(|_| format!("<oid {referenced}>"));
                    return Err(DbError::new(
                        "23503",
                        format!(
                            "cannot truncate a table referenced in a foreign key constraint (table \"{referencing_name}\" references \"{referenced_name}\")"
                        ),
                    ));
                }
            }
        }

        let restart_identity = truncate.restart_identity.unwrap_or(false);
        let mut ddl_changed = false;

        for oid in &targets {
            if self.clear_relation_data(*oid, restart_identity)? {
                ddl_changed = true;
            }
        }

        if ddl_changed {
            self.persist_ddl()?;
        }

        Ok(QueryResult::command("TRUNCATE TABLE"))
    }

    /// Removes every row and index entry of `oid`, leaving its table
    /// definition intact. Returns whether durable DDL metadata changed.
    fn clear_relation_data(&mut self, oid: Oid, restart_identity: bool) -> Result<bool, DbError> {
        let Ok(relation) = self.catalog.relation_by_oid(oid) else {
            return Ok(false);
        };
        let relation = relation.clone();
        let method = AccessMethod::from_name(&relation.options.access_method);
        let column_count = relation.visible_attributes().count();
        self.relations.remove(&oid.value());
        match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                let _ = fs::remove_file(&path);
                for suffix in [".fsm", ".vm", ".toast"] {
                    let _ = fs::remove_file(format!("{}{suffix}", path.display()));
                }
                let table = create_heap_storage(&self.data_dir, oid.value(), &path)?;
                self.relations
                    .insert(oid.value(), TableStorage::Heap(Box::new(table)));
            }
            AccessMethod::Columnar => {
                let path = columnar_path(&self.data_dir, oid.value());
                let _ = fs::remove_dir_all(&path);
                let table = ColumnarTable::create(&path, column_count, ColumnarOptions::default())
                    .map_err(columnar_error)?;
                self.relations
                    .insert(oid.value(), TableStorage::Columnar(Box::new(table)));
            }
        }
        let index_oids: Vec<u32> = self
            .indexes
            .values()
            .filter(|index| index.entry.relation == oid)
            .map(|index| index.entry.oid.value())
            .collect();
        for index_oid in index_oids {
            if let Some(index) = self.indexes.get_mut(&index_oid) {
                index.rows.clear();
                let path = index_path(&self.data_dir, index_oid);
                let btree = BTreeIndex::create(&path, index.entry.unique).map_err(index_error)?;
                index.btree = btree;
            }
        }

        self.catalog.clear_relation_statistics(oid);
        let mut ddl_changed = self.ddl.relation_statistics.remove(&oid.value()).is_some();

        if restart_identity {
            let owned_sequence_oids: Vec<u32> = self
                .ddl
                .sequences
                .values()
                .filter(|sequence| {
                    sequence
                        .owned_by
                        .is_some_and(|(rel_oid, _)| rel_oid == oid.value())
                })
                .map(|sequence| sequence.oid)
                .collect();
            for seq_oid in owned_sequence_oids {
                if let Some(sequence) = self.ddl.sequences.get_mut(&seq_oid) {
                    sequence.last_value = sequence.start;
                    sequence.is_called = false;
                    ddl_changed = true;
                }
            }
        }
        Ok(ddl_changed)
    }

    fn analyze(
        &mut self,
        analyze: &AnalyzeStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let oids = self.target_relation_oids(&analyze.tables)?;
        let mut analyzed = false;
        for oid in oids {
            let relation = self
                .catalog
                .relation_by_oid(oid)
                .map_err(catalog_error)?
                .clone();
            if relation.is_system() {
                continue;
            }
            self.analyze_relation_statistics(oid, snapshot, xid, command_id)?;
            analyzed = true;
        }
        if analyzed {
            self.persist_relations()?;
            self.persist_ddl()?;
        }
        Ok(QueryResult::command("ANALYZE"))
    }

    /// Scans the visible rows of one relation and stores fresh planner
    /// statistics in the catalog and the durable DDL metadata.
    fn analyze_relation_statistics(
        &mut self,
        oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        let attnums: Vec<i16> = relation
            .visible_attributes()
            .map(|attribute| attribute.attnum)
            .collect();
        let rows = self.relation_rows_for_index(oid, snapshot, xid)?;
        let row_count = u64::try_from(rows.len()).unwrap_or(u64::MAX);
        let sample: Vec<&[Datum]> = rows
            .iter()
            .take(ANALYZE_SAMPLE_ROWS)
            .map(|(values, _, _)| values.as_slice())
            .collect();
        let statistics = RelationStatistics::from_sample(&attnums, &sample, row_count);
        let width = f64::from(rusty_planner::cost::tuple_width(&relation));
        let pages = ((statistics.row_count as f64 * width)
            / rusty_planner::cost::BLOCK_SIZE)
            .ceil()
            .max(1.0);
        let mut updated = relation;
        updated.reltuples = statistics.row_count as f32;
        updated.relpages = if pages >= f64::from(i32::MAX) {
            i32::MAX
        } else {
            pages as i32
        };
        self.catalog
            .replace_relation(updated)
            .map_err(catalog_error)?;
        self.catalog
            .set_relation_statistics(oid, statistics.clone());
        self.ddl.relation_statistics.insert(oid.value(), statistics);
        self.update_class_row(oid, snapshot, xid, command_id)?;
        Ok(())
    }

    fn cluster(&mut self, cluster: &rusty_sql::ast::ClusterStmt) -> Result<QueryResult, DbError> {
        if cluster.table.is_none() && cluster.index.is_none() {
            return Ok(QueryResult::command("CLUSTER"));
        }
        if let Some(index_name) = &cluster.index {
            let table_name = cluster.table.as_ref().ok_or_else(|| {
                DbError::new(sqlstate::SYNTAX_ERROR, "CLUSTER ... USING requires a table name")
            })?;
            let (relation_oid, relation_name) = {
                let relation = self.resolve_relation(table_name)?;
                (relation.oid, relation.name.clone())
            };
            let index_simple = index_name
                .parts
                .last()
                .map(|part| part.value.clone())
                .unwrap_or_default();
            let found = self.indexes.values().any(|index| {
                index.entry.relation == relation_oid && index.entry.name == index_simple
            });
            if !found {
                return Err(DbError::new(
                    "42704",
                    format!(
                        "index \"{}\" for table \"{}\" does not exist",
                        index_simple, relation_name
                    ),
                ));
            }
            return Ok(QueryResult::command("CLUSTER"));
        }
        if let Some(name) = &cluster.table {
            if self.resolve_relation(name).is_ok() {
                return Ok(QueryResult::command("CLUSTER"));
            }
            let simple = name
                .parts
                .last()
                .map(|part| part.value.clone())
                .unwrap_or_default();
            let is_index = self.indexes.values().any(|index| index.entry.name == simple);
            if is_index {
                return Ok(QueryResult::command("CLUSTER"));
            }
            return Err(undefined_relation(&simple));
        }
        Ok(QueryResult::command("CLUSTER"))
    }

    fn vacuum(
        &mut self,
        vacuum: &VacuumStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let oids = self.target_relation_oids(&vacuum.tables)?;
        let oldest_xmin = self.oldest_active_xmin();
        let mut analyzed = false;
        for oid in oids {
            if self.vacuum_relation(
                oid,
                vacuum.analyze,
                snapshot,
                xid,
                command_id,
                oldest_xmin,
            )? {
                analyzed = true;
            }
        }
        if analyzed {
            self.persist_relations()?;
            self.persist_ddl()?;
        }
        Ok(QueryResult::command("VACUUM"))
    }

    /// The oldest xid any live transaction can still see.
    fn oldest_active_xmin(&self) -> TransactionId {
        self.active
            .first()
            .map(|raw| TransactionId::from_u32(*raw))
            .unwrap_or(self.next_xid)
    }

    /// Vacuums one relation, optionally refreshing its planner statistics.
    ///
    /// Returns `true` when the statistics were refreshed.
    fn vacuum_relation(
        &mut self,
        oid: Oid,
        analyze: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        oldest_xmin: TransactionId,
    ) -> Result<bool, DbError> {
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        if relation.is_system() {
            return Ok(false);
        }
        let method = AccessMethod::from_name(&relation.options.access_method);
        match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                self.relations.remove(&oid.value());
                let driver = VacuumDriver::new(&path, VacuumOptions::new().with_analyze(analyze));
                let params = VacuumParams::new(snapshot, &self.clog, xid, oldest_xmin);
                let outcome = driver.vacuum(&params).map_err(vacuum_error)?;
                let table = HeapTable::open(&path).map_err(heap_error)?;
                // Vacuum rewrote the heap without WAL; start a fresh log so
                // stale pre-vacuum page images are not replayed over it.
                enable_heap_wal(&self.data_dir, oid.value(), &table)?;
                self.relations
                    .insert(oid.value(), TableStorage::Heap(Box::new(table)));
                let dead: BTreeSet<u64> = outcome
                    .dead_tids
                    .iter()
                    .map(|tid| {
                        let (block, offset) = rusty_vacuum::heap_tid(*tid);
                        encode_heap_tid(Tid::new(block, offset))
                    })
                    .collect();
                for index in self
                    .indexes
                    .values_mut()
                    .filter(|index| index.entry.relation == oid)
                {
                    index.rows.retain(|row| !dead.contains(&row.tid));
                }
            }
            AccessMethod::Columnar => {
                let storage = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
                let TableStorage::Columnar(table) = storage else {
                    return Err(wrong_storage());
                };
                table
                    .vacuum_mvcc(oldest_xmin, &self.clog)
                    .map_err(columnar_error)?;
                if analyze {
                    table.analyze().map_err(columnar_error)?;
                }
            }
        }
        self.stats.record_vacuum(oid.value());
        if analyze {
            self.analyze_relation_statistics(oid, snapshot, xid, command_id)?;
        }
        Ok(analyze)
    }

    /// Runs one autovacuum pass over every user table.
    ///
    /// Each relation is evaluated with the activity counters gathered since
    /// the server started; a relation that crosses a threshold gets one
    /// implicit maintenance transaction for its selected actions. Failures
    /// are counted and do not stop the cycle.
    fn autovacuum_cycle(
        &mut self,
        config: &AutoVacuumConfig,
    ) -> Result<AutoVacuumReport, DbError> {
        let mut report = AutoVacuumReport::default();
        let database = self
            .catalog
            .databases()
            .next()
            .map(|entry| entry.name.clone())
            .unwrap_or_else(|| "postgres".to_owned());
        let relations: Vec<Relation> = self
            .catalog
            .relations()
            .filter(|relation| {
                matches!(relation.relkind, RelKind::Table | RelKind::PartitionedTable)
            })
            .filter(|relation| !relation.is_system())
            .filter(|relation| {
                self.catalog
                    .namespace_by_oid(relation.namespace)
                    .map_or(false, |namespace| {
                        !namespace.name.starts_with("pg_temp")
                            && namespace.name != "pg_toast"
                            && namespace.name != "information_schema"
                    })
            })
            .cloned()
            .collect();
        let now = self.next_xid;
        for relation in relations {
            let oid = relation.oid;
            let Some((live, inserted, updated, deleted)) =
                self.stats.table_activity(oid.value())
            else {
                continue;
            };
            let live_tuples = u64::try_from(live.max(0)).unwrap_or(u64::MAX);
            let modifications = inserted.saturating_add(updated).saturating_add(deleted);
            let marks = self
                .autovacuum_marks
                .get(&oid.value())
                .copied()
                .unwrap_or_default();
            let activity = TableActivity::new(oid.value(), now)
                .with_live_tuples(live_tuples)
                .with_dead_tuples(deleted.saturating_sub(marks.deletes))
                .with_modifications_since_analyze(
                    modifications.saturating_sub(marks.modifications),
                )
                .with_inserts_since_vacuum(inserted.saturating_sub(marks.inserts));
            let actions = config.actions_for(&activity, now);
            let analyze = actions.contains(&AutoVacuumAction::Analyze);
            let vacuum = actions
                .iter()
                .any(|action| {
                    matches!(action, AutoVacuumAction::Vacuum | AutoVacuumAction::Freeze)
                })
                && relation.relkind == RelKind::Table;
            if !analyze && !vacuum {
                continue;
            }
            let mut context = TxnContext::default();
            context.backend_pid = 0;
            context.user = "postgres".to_owned();
            context.database = database.clone();
            context.isolation = IsolationLevel::ReadCommitted;
            let (implicit, command_id, snapshot) = match self.begin_statement(&mut context, true) {
                Ok(prepared) => prepared,
                Err(_) => {
                    report.failed += 1;
                    continue;
                }
            };
            let xid = context.xid.unwrap_or(TransactionId::INVALID);
            self.current_xid = xid;
            let oldest_xmin = self.oldest_active_xmin();
            let mut analyzed = false;
            let mut vacuumed = false;
            let outcome: Result<(), DbError> = (|| {
                if vacuum
                    && self.vacuum_relation(
                        oid,
                        analyze,
                        &snapshot,
                        xid,
                        command_id,
                        oldest_xmin,
                    )?
                {
                    vacuumed = true;
                    analyzed = true;
                } else if vacuum {
                    vacuumed = true;
                }
                if analyze && !analyzed {
                    self.analyze_relation_statistics(oid, &snapshot, xid, command_id)?;
                    analyzed = true;
                }
                if analyzed || vacuumed {
                    self.persist_relations()?;
                    self.persist_ddl()?;
                }
                Ok(())
            })();
            self.end_statement(&mut context, implicit, outcome.is_ok());
            self.current_xid = TransactionId::INVALID;
            match outcome {
                Ok(()) => {
                    let marks = self.autovacuum_marks.entry(oid.value()).or_default();
                    if analyzed {
                        marks.modifications = modifications;
                        report.analyzed += 1;
                    }
                    if vacuumed {
                        marks.deletes = deleted;
                        marks.inserts = inserted;
                        report.vacuumed += 1;
                    }
                }
                Err(_) => {
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }

    fn comment(
        &mut self,
        comment: &CommentStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let kind = comment.object_type.to_ascii_uppercase();
        let (class_oid, object_oid, object_sub_id) = match kind.as_str() {
            "TABLE" | "VIEW" | "MATERIALIZED VIEW" | "SEQUENCE" => {
                let relation = self.resolve_relation(&comment.object)?;
                let expected = match kind.as_str() {
                    "VIEW" => Some(RelKind::View),
                    "MATERIALIZED VIEW" => Some(RelKind::MaterializedView),
                    "SEQUENCE" => Some(RelKind::Sequence),
                    "TABLE" => None,
                    _ => None,
                };
                if let Some(expected) = expected {
                    if relation.relkind != expected {
                        let label = kind.to_ascii_lowercase();
                        return Err(DbError::new(
                            "42809",
                            format!("\"{}\" is not a {label}", relation.name),
                        ));
                    }
                } else if !matches!(
                    relation.relkind,
                    RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable
                ) {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", relation.name),
                    ));
                }
                (PG_CLASS_RELATION, relation.oid, 0_i32)
            }
            "INDEX" => {
                let name = comment
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                let oid = self
                    .indexes
                    .values()
                    .find(|index| index.entry.name == name)
                    .map(|index| index.entry.oid)
                    .ok_or_else(|| {
                        DbError::new("42704", format!("index \"{name}\" does not exist"))
                    })?;
                (PG_CLASS_RELATION, oid, 0_i32)
            }
            "COLUMN" => {
                let parts = &comment.object.parts;
                if parts.len() < 2 {
                    return Err(DbError::new(
                        sqlstate::SYNTAX_ERROR,
                        "COMMENT ON COLUMN requires table.column",
                    ));
                }
                let column = parts.last().expect("checked length").value.clone();
                let table_name = ObjectName {
                    parts: parts[..parts.len() - 1].to_vec(),
                    span: comment.object.span,
                };
                let relation = self.resolve_relation(&table_name)?;
                let attribute = relation
                    .attribute(&column)
                    .map_err(|_| DbError::undefined_column(&column))?;
                (PG_CLASS_RELATION, relation.oid, i32::from(attribute.attnum))
            }
            "SCHEMA" => {
                let schema_name = comment
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                let namespace = self.catalog.namespace(&schema_name).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{schema_name}\" does not exist"),
                    )
                })?;
                (PG_NAMESPACE_RELATION, namespace.oid, 0_i32)
            }
            "TYPE" => {
                let entry = self.resolve_type_entry(&comment.object)?;
                (PG_TYPE_RELATION, entry.oid, 0_i32)
            }
            "FUNCTION" | "PROCEDURE" => {
                let function_name = comment
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                let namespace_oid = if comment.object.parts.len() == 2 {
                    Some(
                        self.catalog
                            .namespace(&comment.object.parts[0].value)
                            .map_err(|_| {
                                DbError::new(
                                    sqlstate::INVALID_SCHEMA_NAME,
                                    format!(
                                        "schema \"{}\" does not exist",
                                        comment.object.parts[0].value
                                    ),
                                )
                            })?
                            .oid,
                    )
                } else {
                    None
                };
                let mut arg_types = Vec::new();
                if let Some(signature) = &comment.arguments {
                    for type_name in signature {
                        let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                        arg_types.push(Oid::new(exec_oid));
                    }
                }
                let has_signature = comment
                    .arguments
                    .as_ref()
                    .is_some_and(|signature| !signature.is_empty());
                let candidates: Vec<_> = self
                    .catalog
                    .functions()
                    .filter(|entry| {
                        entry.name == function_name
                            && namespace_oid.is_none_or(|namespace| entry.namespace == namespace)
                            && (!has_signature || entry.arg_types == arg_types)
                    })
                    .cloned()
                    .collect();
                if candidates.is_empty() {
                    return Err(DbError::new(
                        sqlstate::UNDEFINED_FUNCTION,
                        format!("could not find a function named \"{function_name}\""),
                    ));
                }
                if candidates.len() > 1 && !has_signature {
                    return Err(DbError::new(
                        "42725",
                        format!("function name \"{function_name}\" is not unique"),
                    )
                    .with_hint("Specify the argument list to select the function unambiguously."));
                }
                (PG_PROC_RELATION, candidates[0].oid, 0_i32)
            }
            other => {
                return Err(DbError::feature_not_supported(&format!(
                    "COMMENT ON {other}"
                )));
            }
        };
        let objoid = self.system_column(PG_DESCRIPTION_RELATION, "objoid")?;
        let classoid = self.system_column(PG_DESCRIPTION_RELATION, "classoid")?;
        let subid = self.system_column(PG_DESCRIPTION_RELATION, "objsubid")?;
        self.delete_system_rows(
            PG_DESCRIPTION_RELATION,
            |row| {
                row.get(objoid) == Some(&Datum::Oid(object_oid.value()))
                    && row.get(classoid) == Some(&Datum::Oid(class_oid.value()))
                    && row.get(subid) == Some(&Datum::Int4(object_sub_id))
            },
            snapshot,
            xid,
            command_id,
        )?;
        let key = (class_oid.value(), object_oid.value(), object_sub_id);
        if let Some(text) = &comment.comment {
            self.insert_system_row(
                PG_DESCRIPTION_RELATION,
                &[
                    ("objoid", Datum::Oid(object_oid.value())),
                    ("classoid", Datum::Oid(class_oid.value())),
                    ("objsubid", Datum::Int4(object_sub_id)),
                    ("description", Datum::Text(text.clone())),
                ],
                xid,
                command_id,
            )?;
            self.ddl.comments.insert(key, text.clone());
        } else {
            self.ddl.comments.remove(&key);
        }
        self.persist_ddl()?;
        Ok(QueryResult::command("COMMENT"))
    }

    fn security_label(
        &mut self,
        label: &SecurityLabelStmt,
        _snapshot: &Snapshot,
    ) -> Result<QueryResult, DbError> {
        let kind = label.object_type.to_ascii_uppercase();
        match kind.as_str() {
            "TABLE" | "VIEW" | "MATERIALIZED VIEW" | "SEQUENCE" => {
                let relation = self.resolve_relation(&label.object)?;
                let expected = match kind.as_str() {
                    "VIEW" => Some(RelKind::View),
                    "MATERIALIZED VIEW" => Some(RelKind::MaterializedView),
                    "SEQUENCE" => Some(RelKind::Sequence),
                    "TABLE" => None,
                    _ => None,
                };
                if let Some(expected) = expected {
                    if relation.relkind != expected {
                        let label_kind = kind.to_ascii_lowercase();
                        return Err(DbError::new(
                            "42809",
                            format!("\"{}\" is not a {label_kind}", relation.name),
                        ));
                    }
                } else if !matches!(
                    relation.relkind,
                    RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable
                ) {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a table", relation.name),
                    ));
                }
            }
            "INDEX" => {
                let name = label
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                let exists = self.indexes.values().any(|index| index.entry.name == name);
                if !exists {
                    return Err(DbError::new("42704", format!("index \"{name}\" does not exist")));
                }
            }
            "COLUMN" => {
                let parts = &label.object.parts;
                if parts.len() < 2 {
                    return Err(DbError::new(
                        sqlstate::SYNTAX_ERROR,
                        "SECURITY LABEL ON COLUMN requires table.column",
                    ));
                }
                let column = parts.last().expect("checked length").value.clone();
                let table_name = ObjectName {
                    parts: parts[..parts.len() - 1].to_vec(),
                    span: label.object.span,
                };
                let relation = self.resolve_relation(&table_name)?;
                relation
                    .attribute(&column)
                    .map_err(|_| DbError::undefined_column(&column))?;
            }
            "SCHEMA" => {
                let schema_name = label
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                self.catalog.namespace(&schema_name).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{schema_name}\" does not exist"),
                    )
                })?;
            }
            "TYPE" | "DOMAIN" => {
                let _ = self.resolve_type_entry(&label.object)?;
            }
            "ROLE" => {
                let role_name = label
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                if self.catalog.role(&role_name).is_err() {
                    return Err(DbError::new(
                        "42704",
                        format!("role \"{role_name}\" does not exist"),
                    ));
                }
            }
            "DATABASE" => {
                let db_name = label
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                if self.catalog.database(&db_name).is_err() {
                    return Err(DbError::new(
                        "42704",
                        format!("database \"{db_name}\" does not exist"),
                    ));
                }
            }
            "FUNCTION" | "PROCEDURE" | "ROUTINE" => {
                let name = label
                    .object
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                let namespace_oid = if label.object.parts.len() == 2 {
                    Some(
                        self.catalog
                            .namespace(&label.object.parts[0].value)
                            .map_err(|_| {
                                DbError::new(
                                    sqlstate::INVALID_SCHEMA_NAME,
                                    format!("schema \"{}\" does not exist", label.object.parts[0].value),
                                )
                            })?
                            .oid,
                    )
                } else {
                    None
                };
                let exists = self.catalog.functions().any(|entry| {
                    entry.name == name
                        && namespace_oid.is_none_or(|namespace| entry.namespace == namespace)
                });
                if !exists {
                    return Err(DbError::new(
                        sqlstate::UNDEFINED_FUNCTION,
                        format!("function \"{name}\" does not exist"),
                    ));
                }
            }
            _ => {
                // Minimal no-op for other object kinds (tablespace, language, etc.).
            }
        }
        Ok(QueryResult::command("SECURITY LABEL"))
    }

    fn insert_class_row(
        &mut self,
        relation: &Relation,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relnatts = i16::try_from(relation.visible_attributes().count()).unwrap_or(i16::MAX);
        let relam = AccessMethod::from_name(&relation.options.access_method);
        self.insert_system_row(
            PG_CLASS_RELATION,
            &[
                ("oid", Datum::Oid(relation.oid.value())),
                ("relname", Datum::Text(relation.name.clone())),
                ("relnamespace", Datum::Oid(relation.namespace.value())),
                ("relkind", Datum::Text(relation.relkind.code().to_string())),
                ("relowner", Datum::Oid(relation.owner.value())),
                ("relam", Datum::Oid(relam.am_oid().value())),
                ("relfilenode", Datum::Oid(relation.oid.value())),
                (
                    "relpersistence",
                    Datum::Text(relation.persistence.code().to_string()),
                ),
                ("relnatts", Datum::Int2(relnatts)),
                ("relacl", acl_datum(&relation.acl)),
                ("relispartition", Datum::Bool(relation.is_partition())),
                ("relrowsecurity", Datum::Bool(relation.row_security)),
                ("relforcerowsecurity", Datum::Bool(relation.force_row_security)),
                ("relpages", Datum::Int4(relation.relpages)),
                ("reltuples", Datum::Float4(relation.reltuples)),
                (
                    "relpartbound",
                    relation
                        .partition_bound
                        .as_ref()
                        .map_or(Datum::Null, |bound| Datum::Text(bound.render_display())),
                ),
            ],
            xid,
            command_id,
        )
    }

    /// Replaces the `pg_class` row of `relation_oid` with the current catalog
    /// state.
    fn update_class_row(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = self
            .catalog
            .relation_by_oid(relation_oid)
            .map_err(catalog_error)?
            .clone();
        self.delete_class_row(relation_oid, snapshot, xid, command_id)?;
        self.insert_class_row(&relation, xid, command_id)
    }

    fn insert_attribute_row(
        &mut self,
        relation_oid: Oid,
        attribute: &Attribute,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let type_oid = self
            .ddl
            .declared_types
            .get(&(relation_oid.value(), attribute.attnum))
            .copied()
            .unwrap_or(attribute.type_oid.value());
        self.insert_system_row(
            PG_ATTRIBUTE_RELATION,
            &[
                ("attrelid", Datum::Oid(relation_oid.value())),
                ("attname", Datum::Text(attribute.name.clone())),
                ("atttypid", Datum::Oid(type_oid)),
                ("attnum", Datum::Int2(attribute.attnum)),
                ("atttypmod", Datum::Int4(attribute.typmod)),
                ("attnotnull", Datum::Bool(attribute.not_null)),
                ("attisdropped", Datum::Bool(attribute.dropped)),
                ("atthasdef", Datum::Bool(attribute.default_expr.is_some())),
                ("attacl", acl_datum(&attribute.acl)),
            ],
            xid,
            command_id,
        )
    }

    /// Replaces the `pg_attribute` row of one column.
    fn update_attribute_row(
        &mut self,
        relation_oid: Oid,
        attribute: &Attribute,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        self.delete_attribute_row(relation_oid, attribute.attnum, snapshot, xid, command_id)?;
        self.insert_attribute_row(relation_oid, attribute, xid, command_id)
    }

    fn delete_attribute_row(
        &mut self,
        relation_oid: Oid,
        attnum: i16,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let attrelid = self.system_column(PG_ATTRIBUTE_RELATION, "attrelid")?;
        let attnum_position = self.system_column(PG_ATTRIBUTE_RELATION, "attnum")?;
        let raw = relation_oid.value();
        self.delete_system_rows(
            PG_ATTRIBUTE_RELATION,
            |row| {
                row.get(attrelid) == Some(&Datum::Oid(raw))
                    && row.get(attnum_position) == Some(&Datum::Int2(attnum))
            },
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    fn delete_class_row(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let oid = self.system_column(PG_CLASS_RELATION, "oid")?;
        let raw = relation_oid.value();
        self.delete_system_rows(
            PG_CLASS_RELATION,
            |row| row.get(oid) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    /// Inserts the `pg_attrdef` row of one column default.
    fn insert_attrdef_row(
        &mut self,
        relation_oid: Oid,
        attnum: i16,
        expression: &str,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let row_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        self.insert_system_row(
            PG_ATTRDEF_RELATION,
            &[
                ("oid", Datum::Oid(row_oid.value())),
                ("adrelid", Datum::Oid(relation_oid.value())),
                ("adnum", Datum::Int2(attnum)),
                ("adbin", Datum::Text(expression.to_owned())),
            ],
            xid,
            command_id,
        )
    }

    /// Deletes the `pg_attrdef` rows of one column.
    fn delete_attrdef_row(
        &mut self,
        relation_oid: Oid,
        attnum: i16,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation_position = self.system_column(PG_ATTRDEF_RELATION, "adrelid")?;
        let attnum_position = self.system_column(PG_ATTRDEF_RELATION, "adnum")?;
        let raw = relation_oid.value();
        self.delete_system_rows(
            PG_ATTRDEF_RELATION,
            |row| {
                row.get(relation_position) == Some(&Datum::Oid(raw))
                    && row.get(attnum_position) == Some(&Datum::Int2(attnum))
            },
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    /// Deletes auxiliary catalog rows attached to a relation or index.
    fn delete_relation_aux_rows(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let raw = relation_oid.value();
        let target_oid = Datum::Oid(raw);
        for (catalog_oid, column) in [
            (PG_DESCRIPTION_RELATION, "objoid"),
            (PG_TRIGGER_RELATION, "tgrelid"),
            (PG_POLICY_RELATION, "polrelid"),
            (PG_REWRITE_RELATION, "ev_class"),
            (PG_ATTRDEF_RELATION, "adrelid"),
            (PG_STATISTIC_RELATION, "starelid"),
            (PG_INHERITS_RELATION, "inhrelid"),
            (PG_INHERITS_RELATION, "inhparent"),
            (PG_PARTITIONED_TABLE_RELATION, "partrelid"),
            (rusty_catalog::PG_CONSTRAINT_RELATION, "conrelid"),
            (rusty_catalog::PG_CONSTRAINT_RELATION, "confrelid"),
        ] {
            let Ok(position) = self.system_column(catalog_oid, column) else {
                continue;
            };
            let target = target_oid.clone();
            self.delete_system_rows(
                catalog_oid,
                |row| row.get(position) == Some(&target),
                snapshot,
                xid,
                command_id,
            )?;
        }
        for column in ["objid", "refobjid"] {
            let Ok(position) = self.system_column(rusty_catalog::PG_DEPEND_RELATION, column) else {
                continue;
            };
            let target = Datum::Oid(raw);
            self.delete_system_rows(
                rusty_catalog::PG_DEPEND_RELATION,
                |row| row.get(position) == Some(&target),
                snapshot,
                xid,
                command_id,
            )?;
        }
        Ok(())
    }

    fn alter_table(
        &mut self,
        alter: &AlterTableStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let kind = alter.object_kind.to_ascii_uppercase();
        if kind == "INDEX" {
            return self.alter_index(alter, snapshot, xid, command_id);
        }
        let expected = match kind.as_str() {
            "VIEW" => Some(RelKind::View),
            "MATERIALIZED VIEW" => Some(RelKind::MaterializedView),
            "TABLE" | "FOREIGN TABLE" => None,
            other => {
                return Err(DbError::feature_not_supported(&format!("ALTER {other}")));
            }
        };
        let initial = match self.resolve_relation(&alter.table) {
            Ok(relation) => relation.clone(),
            Err(error) => {
                if alter.if_exists {
                    return Ok(QueryResult::command(format!("ALTER {kind}")));
                }
                return Err(error);
            }
        };
        if initial.is_system() && kind == "TABLE" {
            return Err(DbError::new(
                "42501",
                format!("permission denied for table {}", initial.name),
            ));
        }
        if let Some(expected) = expected {
            if initial.relkind != expected {
                let label = if expected == RelKind::View {
                    "view"
                } else {
                    "materialized view"
                };
                return Err(DbError::new(
                    "42809",
                    format!("\"{}\" is not a {label}", initial.name),
                ));
            }
        } else if !matches!(
            initial.relkind,
            RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable
        ) {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a table", initial.name),
            ));
        }
        for action in &alter.actions {
            let relation = self.resolve_relation(&alter.table)?.clone();
            let oid = relation.oid;
            match action {
                AlterTableAction::AddColumn {
                    if_not_exists,
                    column,
                } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW ADD COLUMN"));
                    }
                    if relation.attribute(&column.name.value).is_ok() {
                        if *if_not_exists {
                            continue;
                        }
                        return Err(DbError::new(
                            "42701",
                            format!(
                                "column \"{}\" of relation \"{}\" already exists",
                                column.name.value, relation.name
                            ),
                        ));
                    }
                    let attnum = relation
                        .columns
                        .iter()
                        .map(|attribute| attribute.attnum)
                        .max()
                        .unwrap_or(0)
                        .saturating_add(1);
                    let (mut attribute, declared) =
                        self.build_column_attribute(column, attnum, &relation.name)?;
                    if let Some(declared_oid) = declared {
                        if let Some(meta) = self.ddl.types.get(&declared_oid) {
                            if meta.kind == UserTypeKind::Domain && meta.not_null {
                                attribute.not_null = true;
                            }
                        }
                    }
                    let serial_oid = serial_type_oid(&column.type_name.words);
                    if serial_oid.is_some()
                        && column.constraints.iter().any(|constraint| {
                            matches!(constraint.kind, ColumnConstraintKind::Default(_))
                        })
                    {
                        return Err(DbError::new(
                            "42601",
                            format!(
                                "multiple default values specified for column \"{}\" of table \"{}\"",
                                column.name.value, relation.name
                            ),
                        ));
                    }
                    let mut generated_expression: Option<String> = None;
                    let mut identity_always: Option<bool> = None;
                    for constraint in &column.constraints {
                        match &constraint.kind {
                            ColumnConstraintKind::Generated { expr, stored } => {
                                if !*stored {
                                    return Err(DbError::new(
                                        sqlstate::FEATURE_NOT_SUPPORTED,
                                        "generated columns with VIRTUAL are not supported",
                                    ));
                                }
                                let mut columns: Vec<(String, i16)> = relation
                                    .visible_attributes()
                                    .map(|attribute| {
                                        (attribute.name.clone(), attribute.attnum)
                                    })
                                    .collect();
                                columns.push((column.name.value.clone(), attnum));
                                let mut generated_attnums: BTreeSet<i16> = self
                                    .ddl
                                    .generated_columns
                                    .iter()
                                    .filter(|((relation_oid, _), _)| {
                                        *relation_oid == oid.value()
                                    })
                                    .map(|((_, generated_attnum), _)| *generated_attnum)
                                    .collect();
                                generated_attnums.insert(attnum);
                                validate_generated_expression(
                                    expr,
                                    attnum,
                                    &column.name.value,
                                    &columns,
                                    &generated_attnums,
                                )?;
                                generated_expression =
                                    Some(rusty_sql::deparse_expr(expr));
                            }
                            ColumnConstraintKind::Identity { always } => {
                                let default = self.create_owned_column_sequence(
                                    relation.namespace,
                                    &relation.name,
                                    &column.name.value,
                                    relation.owner,
                                    oid,
                                    attnum,
                                    attribute.type_oid.value(),
                                    xid,
                                    command_id,
                                )?;
                                attribute.default_expr = Some(default);
                                identity_always = Some(*always);
                            }
                            _ => {}
                        }
                    }
                    if serial_oid.is_some() {
                        let default = self.create_owned_column_sequence(
                            relation.namespace,
                            &relation.name,
                            &column.name.value,
                            relation.owner,
                            oid,
                            attnum,
                            attribute.type_oid.value(),
                            xid,
                            command_id,
                        )?;
                        attribute.default_expr = Some(default);
                    }
                    if attribute.not_null
                        && generated_expression.is_none()
                        && self.relation_has_rows(oid, snapshot, xid)?
                        && attribute.default_expr.is_none()
                    {
                        return Err(DbError::new(
                            "23502",
                            format!(
                                "column \"{}\" of relation \"{}\" contains null values",
                                column.name.value, relation.name
                            ),
                        ));
                    }
                    let mut unique_requests: Vec<(Option<String>, bool)> = Vec::new();
                    let mut check_requests: Vec<(Option<String>, String, String)> = Vec::new();
                    let mut reference_requests: Vec<(
                        Option<String>,
                        String,
                        rusty_sql::ast::Reference,
                    )> = Vec::new();
                    for constraint in &column.constraints {
                        match &constraint.kind {
                            ColumnConstraintKind::PrimaryKey => {
                                unique_requests.push((
                                    constraint.name.as_ref().map(|name| name.value.clone()),
                                    true,
                                ));
                            }
                            ColumnConstraintKind::Unique => {
                                unique_requests.push((
                                    constraint.name.as_ref().map(|name| name.value.clone()),
                                    false,
                                ));
                            }
                            ColumnConstraintKind::Check(expression) => {
                                check_requests.push((
                                    constraint.name.as_ref().map(|name| name.value.clone()),
                                    format!("{}_{}_check", relation.name, column.name.value),
                                    rusty_sql::deparse_expr(expression),
                                ));
                            }
                            ColumnConstraintKind::References(reference) => {
                                reference_requests.push((
                                    constraint.name.as_ref().map(|name| name.value.clone()),
                                    format!("{}_{}_fkey", relation.name, column.name.value),
                                    reference.clone(),
                                ));
                            }
                            _ => {}
                        }
                    }
                    self.catalog
                        .add_attribute(oid, attribute.clone())
                        .map_err(catalog_error)?;
                    if let Some(declared) = declared {
                        self.ddl
                            .declared_types
                            .insert((oid.value(), attnum), declared);
                    }
                    if let Some(default) = &attribute.default_expr {
                        self.ddl
                            .defaults
                            .insert((oid.value(), attnum), default.clone());
                    }
                    if let Some(expression) = &generated_expression {
                        self.ddl
                            .generated_columns
                            .insert((oid.value(), attnum), expression.clone());
                    }
                    if let Some(always) = identity_always {
                        self.ddl
                            .identity_columns
                            .insert((oid.value(), attnum), always);
                    }
                    self.insert_attribute_row(oid, &attribute, xid, command_id)?;
                    if let Some(default) = &attribute.default_expr {
                        self.insert_attrdef_row(oid, attnum, default, xid, command_id)?;
                    }
                    self.update_class_row(oid, snapshot, xid, command_id)?;
                    if self.relations.contains_key(&oid.value()) {
                        let new_relation = self
                            .catalog
                            .relation_by_oid(oid)
                            .map_err(catalog_error)?
                            .clone();
                        self.rewrite_relation_storage(
                            oid,
                            &relation,
                            &new_relation,
                            &BTreeMap::new(),
                            snapshot,
                            xid,
                            command_id,
                        )?;
                    }
                    // The rewritten rows carry the current command id, so
                    // validation must use a snapshot that takes effect after it.
                    let constraint_snapshot = self.snapshot(CommandId::from_u32(
                        command_id.as_u32().saturating_add(1),
                    ));
                    for (explicit, primary) in unique_requests {
                        let updated = self
                            .catalog
                            .relation_by_oid(oid)
                            .map_err(catalog_error)?
                            .clone();
                        let columns = vec![column.name.clone()];
                        self.add_index_constraint(
                            &updated,
                            &alter.table,
                            explicit.as_deref(),
                            &columns,
                            primary,
                            &constraint_snapshot,
                            xid,
                            command_id,
                        )?;
                    }
                    for (explicit, base_name, expression_text) in check_requests {
                        let constraint_name = match explicit {
                            Some(explicit) => {
                                if self
                                    .catalog
                                    .constraints_on(oid)
                                    .any(|existing| existing.name == explicit)
                                {
                                    return Err(constraint_exists(&explicit, &relation.name));
                                }
                                explicit
                            }
                            None => self.choose_constraint_name(oid, &base_name),
                        };
                        let updated = self
                            .catalog
                            .relation_by_oid(oid)
                            .map_err(catalog_error)?
                            .clone();
                        let column_names: Vec<String> = updated
                            .visible_attributes()
                            .map(|attribute| attribute.name.clone())
                            .collect();
                        let rows =
                            self.relation_rows_for_index(oid, &constraint_snapshot, xid)?;
                        for (values, _, _) in &rows {
                            if !evaluate_check_expression(
                                &expression_text,
                                &column_names,
                                values,
                                &constraint_name,
                            )? {
                                return Err(check_constraint_violated_existing(
                                    &updated.name,
                                    &constraint_name,
                                ));
                            }
                        }
                        self.add_check_constraint(
                            oid,
                            updated.namespace,
                            &constraint_name,
                            &expression_text,
                            vec![attribute.attnum],
                            xid,
                            command_id,
                        )?;
                    }
                    for (explicit, base_name, reference) in reference_requests {
                        let constraint_name = match explicit {
                            Some(explicit) => {
                                if self
                                    .catalog
                                    .constraints_on(oid)
                                    .any(|existing| existing.name == explicit)
                                {
                                    return Err(constraint_exists(&explicit, &relation.name));
                                }
                                explicit
                            }
                            None => self.choose_constraint_name(oid, &base_name),
                        };
                        let local_columns = vec![attribute.attnum];
                        let (referenced_oid, referenced_columns) = self
                            .resolve_foreign_key_target(
                                oid,
                                &local_columns,
                                &reference,
                                &constraint_name,
                            )?;
                        self.validate_foreign_key_existing(
                            oid,
                            &local_columns,
                            referenced_oid,
                            &referenced_columns,
                            &constraint_name,
                            &constraint_snapshot,
                            xid,
                        )?;
                        self.add_foreign_key_constraint(
                            oid,
                            relation.namespace,
                            &constraint_name,
                            local_columns,
                            referenced_oid,
                            referenced_columns,
                            reference_action(reference.on_delete),
                            reference_action(reference.on_update),
                            xid,
                            command_id,
                        )?;
                    }
                }
                AlterTableAction::DropColumn { if_exists, name } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW DROP COLUMN"));
                    }
                    let attribute = match relation.attribute(&name.value) {
                        Ok(attribute) => attribute.clone(),
                        Err(_) if *if_exists => continue,
                        Err(_) => return Err(DbError::undefined_column(&name.value)),
                    };
                    self.drop_column_raw(oid, attribute.attnum, snapshot, xid, command_id)?;
                }
                AlterTableAction::RenameColumn { old, new } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW RENAME COLUMN"));
                    }
                    if relation.attribute(&new.value).is_ok() {
                        return Err(DbError::new(
                            "42701",
                            format!(
                                "column \"{}\" of relation \"{}\" already exists",
                                new.value, relation.name
                            ),
                        ));
                    }
                    let attribute = relation
                        .attribute(&old.value)
                        .map_err(|_| DbError::undefined_column(&old.value))?
                        .clone();
                    let mut updated = relation.clone();
                    if let Some(stored) = updated
                        .columns
                        .iter_mut()
                        .find(|stored| stored.attnum == attribute.attnum)
                    {
                        stored.name = new.value.clone();
                    }
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    self.update_attribute_row(oid, &attribute, snapshot, xid, command_id)?;
                    let renamed = self
                        .catalog
                        .attribute_by_number(oid, attribute.attnum)
                        .map_err(catalog_error)?
                        .clone();
                    self.delete_attribute_row(oid, attribute.attnum, snapshot, xid, command_id)?;
                    self.insert_attribute_row(oid, &renamed, xid, command_id)?;
                }
                AlterTableAction::RenameTable(new) => {
                    let namespace = relation.namespace;
                    if self.catalog.relation_in(namespace, &new.value).is_ok() {
                        return Err(DbError::new(
                            "42P07",
                            format!("relation \"{}\" already exists", new.value),
                        ));
                    }
                    let mut updated = relation.clone();
                    updated.name = new.value.clone();
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    self.delete_class_row(oid, snapshot, xid, command_id)?;
                    let renamed = self
                        .catalog
                        .relation_by_oid(oid)
                        .map_err(catalog_error)?
                        .clone();
                    self.insert_class_row(&renamed, xid, command_id)?;
                }
                AlterTableAction::SetDefault { column, value } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW SET DEFAULT"));
                    }
                    let attribute = relation
                        .attribute(&column.value)
                        .map_err(|_| DbError::undefined_column(&column.value))?
                        .clone();
                    let expression = rusty_sql::deparse_expr(value);
                    let attnum = attribute.attnum;
                    self.catalog
                        .set_attribute_default(oid, attnum, Some(expression.clone()))
                        .map_err(catalog_error)?;
                    self.ddl
                        .defaults
                        .insert((oid.value(), attnum), expression.clone());
                    let updated = self
                        .catalog
                        .attribute_by_number(oid, attnum)
                        .map_err(catalog_error)?
                        .clone();
                    self.update_attribute_row(oid, &updated, snapshot, xid, command_id)?;
                    self.delete_attrdef_row(oid, attnum, snapshot, xid, command_id)?;
                    self.insert_attrdef_row(oid, attnum, &expression, xid, command_id)?;
                }
                AlterTableAction::DropDefault { column } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW DROP DEFAULT"));
                    }
                    let attribute = relation
                        .attribute(&column.value)
                        .map_err(|_| DbError::undefined_column(&column.value))?
                        .clone();
                    let attnum = attribute.attnum;
                    self.catalog
                        .set_attribute_default(oid, attnum, None)
                        .map_err(catalog_error)?;
                    self.ddl.defaults.remove(&(oid.value(), attnum));
                    let updated = self
                        .catalog
                        .attribute_by_number(oid, attnum)
                        .map_err(catalog_error)?
                        .clone();
                    self.update_attribute_row(oid, &updated, snapshot, xid, command_id)?;
                    self.delete_attrdef_row(oid, attnum, snapshot, xid, command_id)?;
                }
                AlterTableAction::SetNotNull { column } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW SET NOT NULL"));
                    }
                    let attribute = relation
                        .attribute(&column.value)
                        .map_err(|_| DbError::undefined_column(&column.value))?
                        .clone();
                    let position = relation
                        .visible_attributes()
                        .position(|candidate| candidate.attnum == attribute.attnum)
                        .unwrap_or(0);
                    let rows = self.relation_rows_for_index(oid, snapshot, xid)?;
                    for (values, _, _) in &rows {
                        let value = values.get(position).cloned().unwrap_or_else(|| {
                            attribute
                                .default_expr
                                .as_deref()
                                .and_then(|text| eval_constant_expr(text).ok())
                                .unwrap_or(Datum::Null)
                        });
                        if value.is_null() {
                            return Err(DbError::new(
                                "23502",
                                format!(
                                    "column \"{}\" of relation \"{}\" contains null values",
                                    column.value, relation.name
                                ),
                            ));
                        }
                    }
                    let mut updated = relation.clone();
                    if let Some(stored) = updated
                        .columns
                        .iter_mut()
                        .find(|stored| stored.attnum == attribute.attnum)
                    {
                        stored.not_null = true;
                    }
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    let updated = self
                        .catalog
                        .attribute_by_number(oid, attribute.attnum)
                        .map_err(catalog_error)?
                        .clone();
                    self.update_attribute_row(oid, &updated, snapshot, xid, command_id)?;
                }
                AlterTableAction::DropNotNull { column } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW DROP NOT NULL"));
                    }
                    let attribute = relation
                        .attribute(&column.value)
                        .map_err(|_| DbError::undefined_column(&column.value))?
                        .clone();
                    let mut updated = relation.clone();
                    if let Some(stored) = updated
                        .columns
                        .iter_mut()
                        .find(|stored| stored.attnum == attribute.attnum)
                    {
                        stored.not_null = false;
                    }
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    let updated = self
                        .catalog
                        .attribute_by_number(oid, attribute.attnum)
                        .map_err(catalog_error)?
                        .clone();
                    self.update_attribute_row(oid, &updated, snapshot, xid, command_id)?;
                }
                AlterTableAction::AlterColumnType {
                    column,
                    type_name,
                    using,
                } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported(
                            "ALTER VIEW ALTER COLUMN TYPE",
                        ));
                    }
                    if let Some(using) = using
                        && !matches!(using.kind, ExprKind::ColumnRef(_) | ExprKind::Cast { .. })
                    {
                        return Err(DbError::feature_not_supported(
                            "ALTER COLUMN TYPE with a conversion expression",
                        ));
                    }
                    let attribute = relation
                        .attribute(&column.value)
                        .map_err(|_| DbError::undefined_column(&column.value))?
                        .clone();
                    let (declared_oid, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                    let mut cast_columns = BTreeMap::new();
                    cast_columns.insert(attribute.attnum, exec_oid);
                    let mut updated_relation = relation.clone();
                    if let Some(stored) = updated_relation
                        .columns
                        .iter_mut()
                        .find(|stored| stored.attnum == attribute.attnum)
                    {
                        stored.type_oid = Oid::new(exec_oid);
                    }
                    self.catalog
                        .replace_relation(updated_relation.clone())
                        .map_err(catalog_error)?;
                    if declared_oid != exec_oid {
                        self.ddl
                            .declared_types
                            .insert((oid.value(), attribute.attnum), declared_oid);
                    } else {
                        self.ddl
                            .declared_types
                            .remove(&(oid.value(), attribute.attnum));
                    }
                    let updated_attribute = self
                        .catalog
                        .attribute_by_number(oid, attribute.attnum)
                        .map_err(catalog_error)?
                        .clone();
                    self.update_attribute_row(oid, &updated_attribute, snapshot, xid, command_id)?;
                    self.rewrite_relation_storage(
                        oid,
                        &relation,
                        &updated_relation,
                        &cast_columns,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                AlterTableAction::OwnerTo(role) => {
                    let owner = self.require_role_oid(&role.value)?;
                    let mut updated = relation.clone();
                    updated.owner = owner;
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    self.update_class_row(oid, snapshot, xid, command_id)?;
                }
                AlterTableAction::SetSchema(schema) => {
                    let namespace = self.catalog.namespace(&schema.value).map_err(|_| {
                        DbError::new(
                            sqlstate::INVALID_SCHEMA_NAME,
                            format!("schema \"{}\" does not exist", schema.value),
                        )
                    })?;
                    if self
                        .catalog
                        .relation_in(namespace.oid, &relation.name)
                        .is_ok()
                    {
                        return Err(DbError::new(
                            "42P07",
                            format!(
                                "relation \"{}\" already exists in schema \"{}\"",
                                relation.name, schema.value
                            ),
                        ));
                    }
                    let mut updated = relation.clone();
                    updated.namespace = namespace.oid;
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    self.update_class_row(oid, snapshot, xid, command_id)?;
                }
                AlterTableAction::AttachPartition { partition, bound } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW ATTACH"));
                    }
                    let key = relation.partition_key.as_ref().ok_or_else(|| {
                        DbError::new("42809", format!("\"{}\" is not partitioned", relation.name))
                    })?;
                    let child = self.resolve_relation(partition)?.clone();
                    if !matches!(child.relkind, RelKind::Table | RelKind::PartitionedTable) {
                        return Err(DbError::new(
                            "42809",
                            format!("\"{}\" is not a table", child.name),
                        ));
                    }
                    if !child.parents.is_empty() {
                        return Err(DbError::new(
                            "42P17",
                            format!("table \"{}\" is already a partition", child.name),
                        ));
                    }
                    for parent_attribute in relation.visible_attributes() {
                        match child.attribute(&parent_attribute.name) {
                            Ok(child_attribute) => {
                                if child_attribute.type_oid != parent_attribute.type_oid {
                                    return Err(DbError::new(
                                        "42804",
                                        format!(
                                            "column \"{}\" in child table has a type conflict",
                                            child_attribute.name
                                        ),
                                    ));
                                }
                            }
                            Err(_) => {
                                return Err(DbError::new(
                                    "42804",
                                    format!(
                                        "child table is missing column \"{}\"",
                                        parent_attribute.name
                                    ),
                                ));
                            }
                        }
                    }
                    let attributes: Vec<Attribute> =
                        relation.visible_attributes().cloned().collect();
                    let parsed_bound = parse_partition_bound(bound, key, &attributes)?;
                    self.check_partition_overlap(
                        relation.oid,
                        child.oid,
                        &child.name,
                        Some(&parsed_bound),
                    )?;
                    let mut updated = child.clone();
                    updated.parents = vec![relation.oid];
                    updated.partition_bound = Some(parsed_bound);
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    self.insert_system_row(
                        PG_INHERITS_RELATION,
                        &[
                            ("inhrelid", Datum::Oid(child.oid.value())),
                            ("inhparent", Datum::Oid(relation.oid.value())),
                            ("inhseqno", Datum::Int4(1)),
                        ],
                        xid,
                        command_id,
                    )?;
                    self.update_class_row(child.oid, snapshot, xid, command_id)?;
                }
                AlterTableAction::DetachPartition { partition, .. } => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported("ALTER VIEW DETACH"));
                    }
                    let child = self.resolve_relation(partition)?.clone();
                    if !child.parents.contains(&relation.oid) {
                        return Err(DbError::new(
                            "42809",
                            format!(
                                "\"{}\" is not a partition of \"{}\"",
                                child.name, relation.name
                            ),
                        ));
                    }
                    let mut updated = child.clone();
                    updated.parents.clear();
                    updated.partition_bound = None;
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    let inhrelid = self.system_column(PG_INHERITS_RELATION, "inhrelid")?;
                    let inhparent = self.system_column(PG_INHERITS_RELATION, "inhparent")?;
                    let child_raw = child.oid.value();
                    let parent_raw = relation.oid.value();
                    self.delete_system_rows(
                        PG_INHERITS_RELATION,
                        |row| {
                            row.get(inhrelid) == Some(&Datum::Oid(child_raw))
                                && row.get(inhparent) == Some(&Datum::Oid(parent_raw))
                        },
                        snapshot,
                        xid,
                        command_id,
                    )?;
                    self.update_class_row(child.oid, snapshot, xid, command_id)?;
                }
                AlterTableAction::SetTablespace(tablespace) => {
                    let name = tablespace
                        .parts
                        .last()
                        .map(|part| part.value.clone())
                        .unwrap_or_default();
                    let spc_oid = self.tablespace_oid(&name)?;
                    let mut updated = relation.clone();
                    updated.options.tablespace = Oid::new(spc_oid);
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                }
                AlterTableAction::RowSecurity(action) => {
                    if expected.is_some() {
                        return Err(DbError::feature_not_supported(
                            "ALTER VIEW row security",
                        ));
                    }
                    let mut updated = relation.clone();
                    if let Some(enable) = action.enable {
                        updated.row_security = enable;
                    }
                    if let Some(force) = action.force {
                        updated.force_row_security = force;
                    }
                    self.catalog
                        .replace_relation(updated)
                        .map_err(catalog_error)?;
                    self.update_class_row(oid, snapshot, xid, command_id)?;
                }
                AlterTableAction::EnableTrigger { target, enable } => {
                    let mut targets = Vec::new();
                    match target {
                        rusty_sql::ast::TriggerTarget::Name(name) => {
                            let found = self
                                .ddl
                                .triggers
                                .values()
                                .find(|trigger| {
                                    trigger.relation == oid.value()
                                        && trigger.name == name.value
                                })
                                .map(|trigger| trigger.oid);
                            match found {
                                Some(trigger_oid) => targets.push(trigger_oid),
                                None => {
                                    return Err(DbError::new(
                                        "42704",
                                        format!(
                                            "trigger \"{}\" for table \"{}\" does not exist",
                                            name.value, relation.name
                                        ),
                                    ));
                                }
                            }
                        }
                        rusty_sql::ast::TriggerTarget::All
                        | rusty_sql::ast::TriggerTarget::User => {
                            for trigger in self.ddl.triggers.values() {
                                if trigger.relation == oid.value() {
                                    targets.push(trigger.oid);
                                }
                            }
                        }
                    }
                    for trigger_oid in targets {
                        let Some(mut meta) = self.ddl.triggers.get(&trigger_oid).cloned() else {
                            continue;
                        };
                        if meta.enabled == *enable {
                            continue;
                        }
                        meta.enabled = *enable;
                        self.delete_system_row_by_oid(
                            PG_TRIGGER_RELATION,
                            trigger_oid,
                            snapshot,
                            xid,
                            command_id,
                        )?;
                        self.insert_trigger_row(&meta, xid, command_id)?;
                        self.ddl.triggers.insert(trigger_oid, meta);
                    }
                }
                AlterTableAction::AddConstraint(constraint) => match &constraint.kind {
                    rusty_sql::ast::TableConstraintKind::Check(expression) => {
                        let expression_text = rusty_sql::deparse_expr(expression);
                        let constraint_name = match &constraint.name {
                            Some(explicit) => {
                                if self
                                    .catalog
                                    .constraints_on(oid)
                                    .any(|existing| existing.name == explicit.value)
                                {
                                    return Err(constraint_exists(&explicit.value, &relation.name));
                                }
                                explicit.value.clone()
                            }
                            None => {
                                self.choose_constraint_name(oid, &format!("{}_check", relation.name))
                            }
                        };
                        let column_names: Vec<String> = relation
                            .visible_attributes()
                            .map(|attribute| attribute.name.clone())
                            .collect();
                        let rows = self.relation_rows_for_index(oid, snapshot, xid)?;
                        for (values, _, _) in &rows {
                            if !evaluate_check_expression(
                                &expression_text,
                                &column_names,
                                values,
                                &constraint_name,
                            )? {
                                return Err(check_constraint_violated_existing(
                                    &relation.name,
                                    &constraint_name,
                                ));
                            }
                        }
                        self.add_check_constraint(
                            oid,
                            relation.namespace,
                            &constraint_name,
                            &expression_text,
                            Vec::new(),
                            xid,
                            command_id,
                        )?;
                    }
                    rusty_sql::ast::TableConstraintKind::Unique(columns) => {
                        if expected.is_some() {
                            return Err(DbError::feature_not_supported(
                                "ALTER VIEW ADD CONSTRAINT",
                            ));
                        }
                        self.add_index_constraint(
                            &relation,
                            &alter.table,
                            constraint.name.as_ref().map(|name| name.value.as_str()),
                            columns,
                            false,
                            snapshot,
                            xid,
                            command_id,
                        )?;
                    }
                    rusty_sql::ast::TableConstraintKind::PrimaryKey(columns) => {
                        if expected.is_some() {
                            return Err(DbError::feature_not_supported(
                                "ALTER VIEW ADD CONSTRAINT",
                            ));
                        }
                        self.add_index_constraint(
                            &relation,
                            &alter.table,
                            constraint.name.as_ref().map(|name| name.value.as_str()),
                            columns,
                            true,
                            snapshot,
                            xid,
                            command_id,
                        )?;
                    }
                        rusty_sql::ast::TableConstraintKind::ForeignKey {
                            columns,
                            references,
                        } => {
                            let base_name = format!(
                                "{}_{}_fkey",
                                relation.name,
                                columns
                                    .iter()
                                    .map(|column| column.value.as_str())
                                    .collect::<Vec<_>>()
                                    .join("_")
                            );
                            let constraint_name = match &constraint.name {
                                Some(explicit) => {
                                    if self
                                        .catalog
                                        .constraints_on(oid)
                                        .any(|existing| existing.name == explicit.value)
                                    {
                                        return Err(constraint_exists(
                                            &explicit.value,
                                            &relation.name,
                                        ));
                                    }
                                    explicit.value.clone()
                                }
                                None => self.choose_constraint_name(oid, &base_name),
                            };
                            let mut local_columns = Vec::with_capacity(columns.len());
                            for column in columns {
                                let attribute = relation.attribute(&column.value).map_err(|_| {
                                    DbError::undefined_column(&column.value)
                                })?;
                                local_columns.push(attribute.attnum);
                            }
                            let (referenced_oid, referenced_columns) = self
                                .resolve_foreign_key_target(
                                    oid,
                                    &local_columns,
                                    references,
                                    &constraint_name,
                                )?;
                            self.validate_foreign_key_existing(
                                oid,
                                &local_columns,
                                referenced_oid,
                                &referenced_columns,
                                &constraint_name,
                                snapshot,
                                xid,
                            )?;
                            self.add_foreign_key_constraint(
                                oid,
                                relation.namespace,
                                &constraint_name,
                                local_columns,
                                referenced_oid,
                                referenced_columns,
                                reference_action(references.on_delete),
                                reference_action(references.on_update),
                                xid,
                                command_id,
                            )?;
                        }
                    _ => {
                        return Err(DbError::feature_not_supported(&format!(
                            "ALTER {kind} action {action:?}"
                        )));
                    }
                },
                AlterTableAction::DropConstraint {
                    if_exists,
                    name,
                    cascade: _,
                } => {
                    let constraint = self
                        .catalog
                        .constraints_on(oid)
                        .find(|constraint| constraint.name == name.value)
                        .cloned();
                    if let Some(constraint) = constraint {
                        self.drop_constraint_entry(constraint.oid, snapshot, xid, command_id)?;
                    } else {
                        let index_oid = self
                            .indexes
                            .values()
                            .find(|index| {
                                index.entry.relation == oid
                                    && index.entry.unique
                                    && index.entry.name == name.value
                            })
                            .map(|index| index.entry.oid.value());
                        if let Some(index_oid) = index_oid {
                            self.drop_index_oid(index_oid, snapshot, xid, command_id)?;
                        } else if *if_exists {
                            continue;
                        } else {
                            return Err(constraint_missing(&name.value, &relation.name));
                        }
                    }
                }
                other => {
                    return Err(DbError::feature_not_supported(&format!(
                        "ALTER {kind} action {other:?}"
                    )));
                }
            }
        }
        self.persist_relations()?;
        self.persist_ddl()?;
        Ok(QueryResult::command(format!("ALTER {kind}")))
    }

    fn alter_index(
        &mut self,
        alter: &AlterTableStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let name = alter
            .table
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let index_oid = self.indexes.values().find(|index| index.entry.name == name);
        let Some(index_oid) = index_oid.map(|index| index.entry.oid.value()) else {
            if alter.if_exists {
                return Ok(QueryResult::command("ALTER INDEX"));
            }
            return Err(DbError::new(
                "42P01",
                format!("relation \"{name}\" does not exist"),
            ));
        };
        for action in &alter.actions {
            match action {
                AlterTableAction::RenameTable(new) => {
                    if self
                        .indexes
                        .values()
                        .any(|index| index.entry.name == new.value)
                        || self.indexes.get(&index_oid).is_some_and(|index| {
                            self.catalog
                                .relation_in(index.entry.namespace, &new.value)
                                .is_ok()
                        })
                    {
                        return Err(DbError::new(
                            "42P07",
                            format!("relation \"{}\" already exists", new.value),
                        ));
                    }
                    let Some(index) = self.indexes.get_mut(&index_oid) else {
                        return Ok(QueryResult::command("ALTER INDEX"));
                    };
                    index.entry.name = new.value.clone();
                    let entry = index.entry.clone();
                    let _ = self.catalog.drop_index(entry.oid);
                    self.catalog
                        .add_index(entry.clone())
                        .map_err(catalog_error)?;
                    self.remove_index_rows(Oid::new(index_oid), snapshot, xid, command_id)?;
                    self.write_index_rows(Oid::new(index_oid), entry.relation, xid, command_id)?;
                    self.stats.unregister_relation(index_oid);
                    let schema = self
                        .catalog
                        .namespace_by_oid(entry.namespace)
                        .map_or_else(|_| "public".to_owned(), |ns| ns.name.clone());
                    self.stats.register_relation(
                        index_oid,
                        &entry.name,
                        &schema,
                        true,
                        false,
                        Some(entry.relation.value()),
                    );
                }
                other => {
                    return Err(DbError::feature_not_supported(&format!(
                        "ALTER INDEX action {other:?}"
                    )));
                }
            }
        }
        self.persist_relations()?;
        Ok(QueryResult::command("ALTER INDEX"))
    }

    /// Returns whether a relation currently has at least one visible row.
    fn relation_has_rows(
        &mut self,
        oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<bool, DbError> {
        Ok(!self.relation_rows_for_index(oid, snapshot, xid)?.is_empty())
    }

    /// Creates a unique or plain index over named columns.
    fn create_column_index(
        &mut self,
        table: &ObjectName,
        index_name: String,
        unique: bool,
        columns: &[rusty_sql::ast::Ident],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let index_columns: Vec<IndexColumn> = columns
            .iter()
            .map(|column| IndexColumn {
                expr: Expr {
                    kind: ExprKind::ColumnRef(rusty_sql::ast::ColumnRef {
                        parts: vec![column.clone()],
                    }),
                    span: column.span,
                },
                collate: None,
                opclass: None,
                opclass_options: Vec::new(),
                order: None,
                nulls: None,
                span: column.span,
            })
            .collect();
        let statement = CreateIndexStmt {
            unique,
            concurrently: false,
            if_not_exists: false,
            name: Some(ObjectName {
                parts: vec![rusty_sql::ast::Ident {
                    value: index_name,
                    quoted: false,
                    span: rusty_sql::Span::default(),
                }],
                span: rusty_sql::Span::default(),
            }),
            only: false,
            table: table.clone(),
            method: Some(rusty_sql::ast::Ident {
                value: "btree".to_owned(),
                quoted: false,
                span: rusty_sql::Span::default(),
            }),
            columns: index_columns,
            include: Vec::new(),
            storage_parameters: Vec::new(),
            tablespace: None,
            nulls_not_distinct: false,
            where_clause: None,
            span: rusty_sql::Span::default(),
        };
        self.create_index(&statement, snapshot, xid, command_id)?;
        Ok(())
    }

    /// Removes one column, its catalog rows, and any index or owned sequence
    /// attached to it.
    fn drop_column_raw(
        &mut self,
        oid: Oid,
        attnum: i16,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        if relation
            .columns
            .iter()
            .all(|attribute| attribute.attnum != attnum || attribute.dropped)
        {
            return Ok(());
        }
        let index_oids: Vec<u32> = self
            .indexes
            .values()
            .filter(|index| index.entry.relation == oid && index.entry.columns.contains(&attnum))
            .map(|index| index.entry.oid.value())
            .collect();
        for index_oid in index_oids {
            self.drop_index_oid(index_oid, snapshot, xid, command_id)?;
        }
        let owned: Vec<u32> = self
            .ddl
            .sequences
            .values()
            .filter(|sequence| sequence.owned_by == Some((oid.value(), attnum)))
            .map(|sequence| sequence.oid)
            .collect();
        self.catalog
            .drop_attribute(oid, attnum)
            .map_err(catalog_error)?;
        self.delete_attribute_row(oid, attnum, snapshot, xid, command_id)?;
        self.delete_attrdef_row(oid, attnum, snapshot, xid, command_id)?;
        self.ddl.declared_types.remove(&(oid.value(), attnum));
        self.ddl.defaults.remove(&(oid.value(), attnum));
        self.ddl.generated_columns.remove(&(oid.value(), attnum));
        self.ddl.identity_columns.remove(&(oid.value(), attnum));
        self.update_class_row(oid, snapshot, xid, command_id)?;
        if self.relations.contains_key(&oid.value()) {
            let new_relation = self
                .catalog
                .relation_by_oid(oid)
                .map_err(catalog_error)?
                .clone();
            self.rewrite_relation_storage(
                oid,
                &relation,
                &new_relation,
                &BTreeMap::new(),
                snapshot,
                xid,
                command_id,
            )?;
        }
        for sequence_oid in owned {
            if self.catalog.relation_by_oid(Oid::new(sequence_oid)).is_ok() {
                self.drop_relation_oid(Oid::new(sequence_oid), snapshot, xid, command_id)?;
            }
        }
        Ok(())
    }

    /// Evaluates a column default while rewriting existing rows during
    /// `ALTER TABLE ... ADD COLUMN`. Constant defaults use the regular path;
    /// sequence defaults (`nextval(...)`) are resolved and evaluated through
    /// the sequence runtime so a newly added serial/identity column gets a
    /// distinct value for every existing row.
    fn eval_column_default(&mut self, default: &str) -> Result<Datum, DbError> {
        if let Ok(value) = eval_constant_expr(default) {
            return Ok(value);
        }
        let statements = rusty_sql::parse_sql(&format!("SELECT {default}")).map_err(|error| {
            DbError::new(
                sqlstate::SYNTAX_ERROR,
                format!("invalid expression \"{default}\": {}", error.message),
            )
        })?;
        let Some(statement) = statements.first() else {
            return eval_constant_expr(default);
        };
        let rewritten = self.rewrite_sequence_statement(statement, 0)?;
        let Statement::Select(select) = rewritten else {
            return eval_constant_expr(default);
        };
        let SelectBody::Simple(simple) = select.body else {
            return eval_constant_expr(default);
        };
        let Some(item) = simple.targets.into_iter().next() else {
            return eval_constant_expr(default);
        };
        let rusty_sql::ast::SelectItemKind::Expr(expr) = item.kind else {
            return eval_constant_expr(default);
        };
        let runtime = Arc::new(Mutex::new(SequenceRuntime {
            sequences: self.ddl.sequences.clone(),
            names: self
                .catalog
                .relations()
                .filter(|relation| relation.relkind == RelKind::Sequence)
                .map(|relation| (relation.oid.value(), relation.name.clone()))
                .collect(),
            sessions: self.sequence_sessions.clone(),
            session_id: 0,
            dirty: false,
        }));
        let provider_runtime = Arc::clone(&runtime);
        let provider: rusty_funcs::SequenceProvider = Arc::new(move |name, args| {
            provider_runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .call(name, args)
        });
        rusty_funcs::set_sequence_provider(Some(provider));
        let state = SessionState::new(
            GucMap::with_defaults(),
            "postgres".to_owned(),
            "postgres".to_owned(),
            0,
            0,
        );
        let result = crate::exec::eval_expr(&state, &expr);
        rusty_funcs::set_sequence_provider(None);
        let (sequences, sessions, dirty) = {
            let guard = runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.sequences.clone(),
                guard.sessions.clone(),
                guard.dirty,
            )
        };
        self.sequence_sessions = sessions;
        if dirty {
            self.ddl.sequences = sequences;
            self.persist_ddl()?;
        }
        result.map(|value| value.datum)
    }

    /// Rewrites a relation's storage according to `new_relation`, optional
    /// per-column casts, and rebuilds its indexes.
    #[allow(clippy::too_many_arguments)]
    fn rewrite_relation_storage(
        &mut self,
        oid: Oid,
        old_relation: &Relation,
        new_relation: &Relation,
        cast_columns: &BTreeMap<i16, u32>,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let old_visible: Vec<Attribute> = old_relation.visible_attributes().cloned().collect();
        let existing_rows = self.relation_rows_for_index(oid, snapshot, xid)?;
        let new_visible: Vec<Attribute> = new_relation.visible_attributes().cloned().collect();
        let mut new_rows = Vec::with_capacity(existing_rows.len());
        for (values, _, _) in existing_rows {
            let mut row = Vec::with_capacity(new_visible.len());
            for attribute in &new_visible {
                if let Some(position) = old_visible
                    .iter()
                    .position(|old| old.attnum == attribute.attnum)
                {
                    let old_attribute = &old_visible[position];
                    let mut value = values.get(position).cloned().unwrap_or_else(|| {
                        old_attribute
                            .default_expr
                            .as_deref()
                            .and_then(|text| eval_constant_expr(text).ok())
                            .unwrap_or(Datum::Null)
                    });
                    if let Some(target) = cast_columns.get(&attribute.attnum)
                        && !value.is_null()
                    {
                        value = rusty_funcs::cast(&value, *target)
                            .map_err(|error| DbError::new(error.sqlstate(), error.to_string()))?;
                    }
                    row.push(value);
                } else if let Some(default) = &attribute.default_expr {
                    let default = default.clone();
                    row.push(self.eval_column_default(&default)?);
                } else {
                    row.push(Datum::Null);
                }
            }
            self.compute_generated_columns_row(new_relation, &mut row)?;
            new_rows.push(row);
        }
        if let Some(storage) = self.relations.remove(&oid.value()) {
            match storage {
                TableStorage::Heap(_) => {
                    let path = relation_path(&self.data_dir, oid.value());
                    let _ = fs::remove_file(&path);
                    for suffix in [".fsm", ".vm", ".toast"] {
                        let _ = fs::remove_file(format!("{}{suffix}", path.display()));
                    }
                }
                TableStorage::Columnar(_) => {
                    let _ = fs::remove_dir_all(columnar_path(&self.data_dir, oid.value()));
                }
            }
        }
        let method = AccessMethod::from_name(&new_relation.options.access_method);
        let storage = match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                let table = create_heap_storage(&self.data_dir, oid.value(), &path)?;
                for row in &new_rows {
                    table
                        .insert(HeapTupleHeader::new(xid, command_id), row)
                        .map_err(heap_error)?;
                }
                TableStorage::Heap(Box::new(table))
            }
            AccessMethod::Columnar => {
                let path = columnar_path(&self.data_dir, oid.value());
                let mut table =
                    ColumnarTable::create(&path, new_visible.len(), ColumnarOptions::default())
                        .map_err(columnar_error)?;
                for row in &new_rows {
                    table
                        .insert_mvcc(xid, command_id, std::slice::from_ref(row))
                        .map_err(columnar_error)?;
                }
                table.flush().map_err(columnar_error)?;
                TableStorage::Columnar(Box::new(table))
            }
        };
        self.relations.insert(oid.value(), storage);
        self.rebuild_indexes_for_relation(oid, snapshot, xid)?;
        Ok(())
    }

    /// Rebuilds every index on `relation_oid` from its visible rows.
    fn rebuild_indexes_for_relation(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<(), DbError> {
        let index_oids: Vec<u32> = self
            .indexes
            .values()
            .filter(|index| index.entry.relation == relation_oid)
            .map(|index| index.entry.oid.value())
            .collect();
        let rows = self.relation_rows_for_index(relation_oid, snapshot, xid)?;
        for index_oid in index_oids {
            let Some(mut index) = self.indexes.remove(&index_oid) else {
                continue;
            };
            let path = index_path(&self.data_dir, index_oid);
            let _ = fs::remove_file(&path);
            let mut btree = BTreeIndex::create(&path, index.entry.unique).map_err(index_error)?;
            index.rows.clear();
            for (values, tid, xmin) in &rows {
                if !index_row_matches(&index, values)? {
                    continue;
                }
                let key = index_key(&index, values)?;
                if index.entry.unique
                    && index.rows.iter().any(|existing| {
                        existing.key == key
                            && self.clog.get_status(existing.xmin) != TransactionStatus::Aborted
                    })
                {
                    return Err(unique_violation(&index.entry.name));
                }
                btree
                    .insert(&IndexStorage::key_bytes(&key), rusty_index::Tid::new(*tid))
                    .map_err(index_error)?;
                index.rows.push(IndexRow {
                    key,
                    tid: *tid,
                    xmin: *xmin,
                });
            }
            index.btree = btree;
            self.indexes.insert(index_oid, index);
        }
        Ok(())
    }

    /// Removes one index from storage and the catalog.
    fn drop_index_oid(
        &mut self,
        oid: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        if let Some(index) = self.indexes.remove(&oid) {
            self.stats.unregister_relation(oid);
            let _ = fs::remove_file(index_path(&self.data_dir, oid));
            self.remove_index_rows(Oid::new(oid), snapshot, xid, command_id)?;
            let _ = self.catalog.drop_index(index.entry.oid);
        }
        Ok(())
    }

    /// Removes one relation, its indexes, storage and catalog rows.
    fn drop_relation_oid(
        &mut self,
        oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        if self.catalog.relation_by_oid(oid).is_err() {
            return Ok(());
        }
        self.temp_on_commit.remove(&oid.value());
        self.temp_create_xids.remove(&oid.value());
        self.pending_relations.remove(&oid.value());
        for oids in self.temporary.values_mut() {
            oids.remove(&oid.value());
        }
        let constraint_oids: Vec<Oid> = self
            .catalog
            .constraints_on(oid)
            .map(|constraint| constraint.oid)
            .collect();
        for constraint_oid in constraint_oids {
            let _ = self.catalog.drop_constraint(constraint_oid);
            self.remove_constraint_rows(constraint_oid, snapshot, xid, command_id)?;
        }
        let index_oids: Vec<u32> = self
            .indexes
            .values()
            .filter(|index| index.entry.relation == oid)
            .map(|index| index.entry.oid.value())
            .collect();
        for index_oid in index_oids {
            self.drop_index_oid(index_oid, snapshot, xid, command_id)?;
        }
        self.stats.unregister_relation(oid.value());
        self.remove_relation_rows(oid, snapshot, xid, command_id)?;
        self.delete_relation_aux_rows(oid, snapshot, xid, command_id)?;
        self.ddl
            .triggers
            .retain(|_, trigger| trigger.relation != oid.value());
        self.ddl
            .policies
            .retain(|_, policy| policy.relation != oid.value());
        self.ddl.views.remove(&oid.value());
        self.ddl.sequences.remove(&oid.value());
        self.ddl
            .declared_types
            .retain(|(relation, _), _| *relation != oid.value());
        self.ddl
            .defaults
            .retain(|(relation, _), _| *relation != oid.value());
        self.ddl
            .generated_columns
            .retain(|(relation, _), _| *relation != oid.value());
        self.ddl
            .identity_columns
            .retain(|(relation, _), _| *relation != oid.value());
        self.ddl
            .table_checks
            .retain(|_, check| check.relation != oid.value());
        self.ddl.foreign_keys.retain(|_, foreign_key| {
            foreign_key.relation != oid.value() && foreign_key.referenced_relation != oid.value()
        });
        self.ddl.relation_statistics.remove(&oid.value());
        if let Some(storage) = self.relations.remove(&oid.value()) {
            match storage {
                TableStorage::Heap(_) => {
                    let path = relation_path(&self.data_dir, oid.value());
                    let _ = fs::remove_file(&path);
                    for suffix in [".fsm", ".vm", ".toast"] {
                        let _ = fs::remove_file(format!("{}{suffix}", path.display()));
                    }
                    let _ = fs::remove_dir_all(relation_wal_path(&self.data_dir, oid.value()));
                }
                TableStorage::Columnar(_) => {
                    let _ = fs::remove_dir_all(columnar_path(&self.data_dir, oid.value()));
                }
            }
        }
        let _ = self.catalog.drop_relation(oid);
        self.persist_relations()?;
        self.persist_ddl()?;
        Ok(())
    }

    /// Returns every view that transitively depends on `oid`.
    fn collect_view_dependents(&self, oid: u32) -> Vec<u32> {
        let mut result = Vec::new();
        let mut queue = vec![oid];
        while let Some(current) = queue.pop() {
            let found: Vec<u32> = self
                .ddl
                .views
                .values()
                .filter(|view| {
                    view.oid != oid
                        && view.dependencies.contains(&current)
                        && !result.contains(&view.oid)
                })
                .map(|view| view.oid)
                .collect();
            for found_oid in found {
                if !result.contains(&found_oid) {
                    result.push(found_oid);
                    queue.push(found_oid);
                }
            }
        }
        result
    }

    /// Drops one relation and, when cascading, every object depending on it.
    fn drop_relation_with_dependents(
        &mut self,
        oid: Oid,
        label: &str,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        let dependent_views = self.collect_view_dependents(oid.value());
        if !dependent_views.is_empty() && !cascade {
            let first_oid = dependent_views[0];
            let first_name = self
                .catalog
                .relation_by_oid(Oid::new(first_oid))
                .map(|relation| relation.name.clone())
                .unwrap_or_else(|_| format!("OID {first_oid}"));
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop {label} {} because other objects depend on it",
                    relation.name
                ),
            )
            .with_detail(format!(
                "view {first_name} depends on {label} {}",
                relation.name
            ))
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        if cascade {
            for view_oid in dependent_views {
                if self.catalog.relation_by_oid(Oid::new(view_oid)).is_ok() {
                    self.drop_relation_oid(Oid::new(view_oid), snapshot, xid, command_id)?;
                }
            }
        }
        let referencing_constraints: Vec<(Oid, String, String)> = self
            .catalog
            .constraints()
            .filter(|constraint| {
                constraint.kind == rusty_catalog::ConstraintKind::ForeignKey
                    && constraint.referenced_relation == oid
                    && constraint.relation != oid
            })
            .map(|constraint| {
                let table_name = self
                    .catalog
                    .relation_by_oid(constraint.relation)
                    .map(|referencing| referencing.name.clone())
                    .unwrap_or_else(|_| format!("OID {}", constraint.relation.value()));
                (constraint.oid, constraint.name.clone(), table_name)
            })
            .collect();
        if !referencing_constraints.is_empty() && !cascade {
            let (_, constraint_name, table_name) = &referencing_constraints[0];
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop {label} {} because other objects depend on it",
                    relation.name
                ),
            )
            .with_detail(format!(
                "constraint {constraint_name} on table {table_name} depends on {label} {}",
                relation.name
            ))
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        if cascade {
            for (constraint_oid, _, _) in referencing_constraints {
                if self.catalog.constraint_by_oid(constraint_oid).is_ok() {
                    self.drop_constraint_entry(constraint_oid, snapshot, xid, command_id)?;
                }
            }
        }
        if matches!(relation.relkind, RelKind::Table | RelKind::PartitionedTable) {
            let children: Vec<Oid> = self.catalog.children(oid).map(|child| child.oid).collect();
            if !children.is_empty() && !cascade {
                let child_name = self
                    .catalog
                    .relation_by_oid(children[0])
                    .map(|child| child.name.clone())
                    .unwrap_or_default();
                return Err(DbError::new(
                    "2BP01",
                    format!(
                        "cannot drop table {} because other objects depend on it",
                        relation.name
                    ),
                )
                .with_detail(format!(
                    "table {child_name} depends on table {}",
                    relation.name
                ))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            if cascade {
                for child in children {
                    if self.catalog.relation_by_oid(child).is_ok() {
                        self.drop_relation_with_dependents(
                            child, "table", true, snapshot, xid, command_id,
                        )?;
                    }
                }
            }
        }
        let mut owned_by_dependent: Option<(u32, i16, String, String)> = None;
        if matches!(relation.relkind, RelKind::Sequence) {
            if let Some(meta) = self.ddl.sequences.get(&oid.value()) {
                if let Some((owner_rel, owner_attnum)) = meta.owned_by {
                    if let Ok(owner_relation) = self.catalog.relation_by_oid(Oid::new(owner_rel)) {
                        let attr_name = owner_relation
                            .columns
                            .iter()
                            .find(|attribute| attribute.attnum == owner_attnum && !attribute.dropped)
                            .map(|attribute| attribute.name.clone())
                            .unwrap_or_else(|| format!("column#{owner_attnum}"));
                        owned_by_dependent = Some((
                            owner_rel,
                            owner_attnum,
                            owner_relation.name.clone(),
                            attr_name,
                        ));
                    }
                }
            }
        }
        if let Some((_, _, owner_table, owner_column)) = &owned_by_dependent {
            if !cascade {
                return Err(DbError::new(
                    "2BP01",
                    format!(
                        "cannot drop {label} {} because other objects depend on it",
                        relation.name
                    ),
                )
                .with_detail(format!(
                    "default value for column {owner_column} of table {owner_table} depends on {label} {}",
                    relation.name
                ))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
        }
        let owned_sequences: Vec<u32> = self
            .ddl
            .sequences
            .values()
            .filter(|sequence| sequence.owned_by.map(|(rel, _)| rel) == Some(oid.value()))
            .map(|sequence| sequence.oid)
            .collect();
        if cascade {
            if let Some((owner_rel, owner_attnum, _, _)) = owned_by_dependent {
                let _ = self.ddl.defaults.remove(&(owner_rel, owner_attnum));
                let _ = self.delete_attrdef_row(
                    Oid::new(owner_rel),
                    owner_attnum,
                    snapshot,
                    xid,
                    command_id,
                );
                if let Ok(owner_relation) = self.catalog.relation_by_oid(Oid::new(owner_rel)) {
                    let mut owner_relation = owner_relation.clone();
                    if let Some(attr) = owner_relation
                        .columns
                        .iter_mut()
                        .find(|attribute| attribute.attnum == owner_attnum)
                    {
                        attr.default_expr = None;
                    }
                    let _ = self.catalog.replace_relation(owner_relation);
                }
            }
        }
        self.drop_relation_oid(oid, snapshot, xid, command_id)?;
        for sequence_oid in owned_sequences {
            if self.catalog.relation_by_oid(Oid::new(sequence_oid)).is_ok() {
                self.drop_relation_oid(Oid::new(sequence_oid), snapshot, xid, command_id)?;
            }
        }
        Ok(())
    }

    /// Resolves and type-checks a relation for `DROP`, then drops it.
    #[allow(clippy::too_many_arguments)]
    fn drop_relation_object(
        &mut self,
        name: &ObjectName,
        expected: Option<RelKind>,
        label: &str,
        if_exists: bool,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = match self.resolve_relation(name) {
            Ok(relation) => relation.clone(),
            Err(error) => {
                if if_exists {
                    return Ok(());
                }
                if error.code == "42P01" {
                    let display = name
                        .parts
                        .last()
                        .map(|part| part.value.clone())
                        .unwrap_or_default();
                    return Err(DbError::new(
                        "42P01",
                        format!("{label} \"{display}\" does not exist"),
                    ));
                }
                return Err(error);
            }
        };
        if let Some(expected) = expected {
            if relation.relkind != expected {
                let other = relation_kind_name(relation.relkind);
                let hint = format!(
                    "Use DROP {} to remove a {other}.",
                    drop_kind_name(relation.relkind)
                );
                return Err(DbError::new(
                    "42809",
                    format!("\"{}\" is not a {label}", relation.name),
                )
                .with_hint(hint));
            }
        } else if !matches!(relation.relkind, RelKind::Table | RelKind::PartitionedTable) {
            let other = relation_kind_name(relation.relkind);
            let hint = format!(
                "Use DROP {} to remove a {other}.",
                drop_kind_name(relation.relkind)
            );
            return Err(
                DbError::new("42809", format!("\"{}\" is not a table", relation.name))
                    .with_hint(hint),
            );
        }
        if relation.is_system() {
            return Err(DbError::new(
                "42501",
                format!("permission denied for table {}", relation.name),
            ));
        }
        self.drop_relation_with_dependents(relation.oid, label, cascade, snapshot, xid, command_id)
    }

    /// Handles `CREATE CAST (source AS target) ...`.
    ///
    /// Both type names must resolve the way column types do; the cast itself
    /// is not recorded in the catalog yet, so success only returns the
    /// PostgreSQL `CREATE CAST` command tag.
    fn create_cast(&self, create: &CreateCastStmt) -> Result<QueryResult, DbError> {
        self.resolve_declared_type(&create.source.words)?;
        self.resolve_declared_type(&create.target.words)?;
        Ok(QueryResult::command("CREATE CAST"))
    }

    /// Handles `CREATE TRANSFORM FOR type LANGUAGE lang (...)`.
    ///
    /// The type must resolve the way column types do. The transform functions
    /// are not recorded in a catalog, so the engine tracks the accepted
    /// `(type, language)` pairs to reject duplicates the way PostgreSQL does.
    fn create_transform(&mut self, create: &CreateTransformStmt) -> Result<QueryResult, DbError> {
        self.resolve_declared_type(&create.type_name.words)?;
        let key = transform_key(&create.type_name, &create.language.value);
        if !create.or_replace && self.transforms.contains(&key) {
            return Err(DbError::new(
                "42710",
                format!(
                    "transform for type \"{}\" and language \"{}\" already exists",
                    key.0, key.1
                ),
            ));
        }
        self.transforms.insert(key);
        Ok(QueryResult::command("CREATE TRANSFORM"))
    }

    /// Handles `CREATE EVENT TRIGGER name ON event ...`.
    fn create_event_trigger(
        &mut self,
        create: &rusty_sql::ast::CreateEventTriggerStmt,
    ) -> Result<QueryResult, DbError> {
        let name = create.name.value.to_ascii_lowercase();
        if self.event_triggers.contains(&name) {
            return Err(DbError::new(
                "42710",
                format!("event trigger \"{}\" already exists", create.name.value),
            ));
        }
        self.event_triggers.insert(name);
        Ok(QueryResult::command("CREATE EVENT TRIGGER"))
    }

    /// Handles `ALTER EVENT TRIGGER ...` (tag-only parity).
    fn alter_event_trigger(
        &mut self,
        alter: &rusty_sql::ast::AlterEventTriggerStmt,
    ) -> Result<QueryResult, DbError> {
        let name = alter.name.value.to_ascii_lowercase();
        if !self.event_triggers.contains(&name) {
            return Err(DbError::new(
                "42704",
                format!("event trigger \"{}\" does not exist", alter.name.value),
            ));
        }
        if let rusty_sql::ast::AlterEventTriggerAction::RenameTo(new_name) = &alter.action {
            let new_key = new_name.value.to_ascii_lowercase();
            if new_key != name && self.event_triggers.contains(&new_key) {
                return Err(DbError::new(
                    "42710",
                    format!("event trigger \"{}\" already exists", new_name.value),
                ));
            }
            self.event_triggers.remove(&name);
            self.event_triggers.insert(new_key);
        }
        Ok(QueryResult::command("ALTER EVENT TRIGGER"))
    }

    /// Handles `CREATE OPERATOR name (...)`.
    fn create_operator(
        &mut self,
        create: &rusty_sql::ast::CreateOperatorStmt,
    ) -> Result<QueryResult, DbError> {
        let mut left: Option<String> = None;
        let mut right: Option<String> = None;
        for opt in &create.options {
            match opt.name.to_ascii_uppercase().as_str() {
                "LEFTARG" => {
                    if let Some(value) = &opt.value {
                        self.resolve_declared_type(&type_words(value))?;
                        left = Some(value.clone());
                    }
                }
                "RIGHTARG" => {
                    if let Some(value) = &opt.value {
                        self.resolve_declared_type(&type_words(value))?;
                        right = Some(value.clone());
                    }
                }
                _ => {}
            }
        }
        let key = format!(
            "{}({},{})",
            create.name,
            left.unwrap_or_default().to_ascii_lowercase(),
            right.unwrap_or_default().to_ascii_lowercase()
        );
        if self.operators.contains(&key) {
            return Err(DbError::new(
                "42710",
                format!("operator {} already exists", create.name),
            ));
        }
        self.operators.insert(key);
        Ok(QueryResult::command("CREATE OPERATOR"))
    }

    /// Registers an aggregate in `pg_proc` with `prokind = 'a'`.
    ///
    /// The state type (`STYPE`) becomes the declared return type; the state
    /// function itself is only recorded by name, so no call handler is
    /// installed.
    fn create_aggregate(
        &mut self,
        create: &CreateAggregateStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let mut arg_types = Vec::new();
        if create.legacy {
            if let Some(basetype) = create
                .options
                .iter()
                .find(|option| option.name == "BASETYPE")
                .and_then(|option| option.value.as_deref())
            {
                let (_, exec_oid) = self.resolve_declared_type(&type_words(basetype))?;
                arg_types.push(Oid::new(exec_oid));
            }
        } else {
            for type_name in &create.args {
                let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                arg_types.push(Oid::new(exec_oid));
            }
        }
        let state_type = create
            .options
            .iter()
            .find(|option| option.name == "STYPE")
            .and_then(|option| option.value.as_deref())
            .ok_or_else(|| {
                DbError::new("42P18", "aggregate must have state type")
            })?;
        let (_, state_oid) = self.resolve_declared_type(&type_words(state_type))?;
        let existing = self
            .catalog
            .functions()
            .find(|entry| {
                entry.namespace == namespace
                    && entry.name == name
                    && entry.arg_types == arg_types
            })
            .cloned();
        match existing {
            Some(entry) if entry.kind == FunctionKind::Aggregate => {
                return Err(DbError::new(
                    "42710",
                    format!("aggregate \"{name}\" already exists"),
                ));
            }
            Some(_) => {
                return Err(DbError::new(
                    "42723",
                    format!("function \"{name}\" already exists with same argument types"),
                ));
            }
            None => {}
        }
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let owner = self.owner_oid(user);
        let entry = FunctionEntry::new(oid, &name, namespace, owner, arg_types, Oid::new(state_oid), "")
            .map_err(catalog_error)?
            .with_kind(FunctionKind::Aggregate)
            .with_volatility(Volatility::Immutable);
        self.catalog
            .add_function(entry.clone())
            .map_err(catalog_error)?;
        let meta = FunctionMeta {
            entry,
            language: "internal".to_owned(),
            body: None,
            arg_names: Vec::new(),
            arg_modes: Vec::new(),
            is_procedure: false,
            returns_set: false,
            returns_table: Vec::new(),
            arg_defaults: Vec::new(),
        };
        self.insert_function_row(&meta, xid, command_id)?;
        self.ddl.functions.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE AGGREGATE"))
    }

    #[allow(clippy::too_many_arguments)]
    fn drop_statement(
        &mut self,
        drop: &DropStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        current_user: &str,
        current_database: &str,
    ) -> Result<QueryResult, DbError> {
        match drop.object_type {
            DropObjectType::Table => {
                for name in &drop.names {
                    self.drop_relation_object(
                        name,
                        None,
                        "table",
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP TABLE"))
            }
            DropObjectType::View => {
                for name in &drop.names {
                    self.drop_relation_object(
                        name,
                        Some(RelKind::View),
                        "view",
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP VIEW"))
            }
            DropObjectType::MaterializedView => {
                for name in &drop.names {
                    self.drop_relation_object(
                        name,
                        Some(RelKind::MaterializedView),
                        "materialized view",
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP MATERIALIZED VIEW"))
            }
            DropObjectType::Sequence => {
                for name in &drop.names {
                    self.drop_relation_object(
                        name,
                        Some(RelKind::Sequence),
                        "sequence",
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP SEQUENCE"))
            }
            DropObjectType::Index => {
                let mut dropped = BTreeSet::new();
                for name in &drop.names {
                    let name = name
                        .parts
                        .last()
                        .map(|part| part.value.clone())
                        .unwrap_or_default();
                    let oid = self
                        .indexes
                        .iter()
                        .find(|(_, index)| index.entry.name == name)
                        .map(|(oid, _)| *oid);
                    match oid {
                        Some(oid) => {
                            self.drop_index_oid(oid, snapshot, xid, command_id)?;
                            dropped.insert(oid);
                        }
                        None if drop.if_exists => {}
                        None => {
                            return Err(DbError::new(
                                "42704",
                                format!("index \"{name}\" does not exist"),
                            ));
                        }
                    }
                }
                let _ = dropped;
                self.persist_relations()?;
                Ok(QueryResult::command("DROP INDEX"))
            }
            DropObjectType::Schema => {
                for name in &drop.names {
                    self.drop_schema(
                        name,
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP SCHEMA"))
            }
            DropObjectType::Type => {
                for name in &drop.names {
                    self.drop_type_by_name(
                        name,
                        false,
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP TYPE"))
            }
            DropObjectType::Domain => {
                for name in &drop.names {
                    self.drop_type_by_name(
                        name,
                        true,
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP DOMAIN"))
            }
            DropObjectType::Function => {
                for (position, name) in drop.names.iter().enumerate() {
                    let signature = drop.signatures.get(position);
                    self.drop_function(
                        name,
                        signature.map(Vec::as_slice),
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP FUNCTION"))
            }
            DropObjectType::Aggregate => {
                for (position, name) in drop.names.iter().enumerate() {
                    let signature = drop.signatures.get(position);
                    self.drop_aggregate(
                        name,
                        signature.map(Vec::as_slice),
                        drop.if_exists,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP AGGREGATE"))
            }
            DropObjectType::Database => {
                for name in &drop.names {
                    self.drop_database(
                        name,
                        drop.if_exists,
                        current_database,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP DATABASE"))
            }
            DropObjectType::Role => {
                for name in &drop.names {
                    self.drop_role(
                        name,
                        drop.if_exists,
                        current_user,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP ROLE"))
            }
            DropObjectType::Language => {
                for name in &drop.names {
                    self.drop_language(
                        name,
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP LANGUAGE"))
            }
            DropObjectType::Tablespace => {
                for name in &drop.names {
                    self.drop_tablespace(
                        name,
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP TABLESPACE"))
            }
            DropObjectType::Policy => {
                for name in &drop.names {
                    self.drop_policy(
                        name,
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP POLICY"))
            }
            DropObjectType::Trigger => {
                for name in &drop.names {
                    self.drop_trigger(
                        name,
                        drop.on_object.as_ref(),
                        drop.if_exists,
                        drop.cascade,
                        snapshot,
                        xid,
                        command_id,
                    )?;
                }
                Ok(QueryResult::command("DROP TRIGGER"))
            }
            DropObjectType::Publication => {
                for name in &drop.names {
                    let name = name
                        .parts
                        .last()
                        .map(|part| part.value.clone())
                        .unwrap_or_default();
                    match self.publication_row(&name, snapshot, xid)? {
                        Some(row) => {
                            let oid = row_oid(&row, 0).unwrap_or(0);
                            self.delete_publication_members(oid, snapshot, xid, command_id)?;
                            self.delete_system_rows(
                                PG_PUBLICATION_RELATION,
                                |candidate| row_oid(candidate, 0) == Some(oid),
                                snapshot,
                                xid,
                                command_id,
                            )?;
                        }
                        None if drop.if_exists => {}
                        None => {
                            return Err(DbError::new(
                                "42704",
                                format!("publication \"{name}\" does not exist"),
                            ));
                        }
                    }
                }
                Ok(QueryResult::command("DROP PUBLICATION"))
            }
            DropObjectType::Subscription => {
                for name in &drop.names {
                    let name = name
                        .parts
                        .last()
                        .map(|part| part.value.clone())
                        .unwrap_or_default();
                    match self.subscription_row(&name, snapshot, xid)? {
                        Some(row) => {
                            let oid = row_oid(&row, 0).unwrap_or(0);
                            self.delete_system_rows(
                                PG_SUBSCRIPTION_REL_RELATION,
                                |candidate| row_oid(candidate, 0) == Some(oid),
                                snapshot,
                                xid,
                                command_id,
                            )?;
                            self.delete_system_rows(
                                PG_SUBSCRIPTION_RELATION,
                                |candidate| row_oid(candidate, 0) == Some(oid),
                                snapshot,
                                xid,
                                command_id,
                            )?;
                        }
                        None if drop.if_exists => {}
                        None => {
                            return Err(DbError::new(
                                "42704",
                                format!("subscription \"{name}\" does not exist"),
                            ));
                        }
                    }
                }
                Ok(QueryResult::command("DROP SUBSCRIPTION"))
            }
            DropObjectType::EventTrigger => {
                for name in &drop.names {
                    let key = name
                        .parts
                        .last()
                        .map(|part| part.value.to_ascii_lowercase())
                        .unwrap_or_default();
                    if !self.event_triggers.remove(&key) && !drop.if_exists {
                        return Err(DbError::new(
                            "42704",
                            format!("event trigger \"{}\" does not exist", name.parts.last().map(|p| p.value.as_str()).unwrap_or_default()),
                        ));
                    }
                }
                Ok(QueryResult::command("DROP EVENT TRIGGER"))
            }
            DropObjectType::Operator => {
                for (position, name) in drop.names.iter().enumerate() {
                    let raw = name
                        .parts
                        .iter()
                        .map(|p| p.value.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    let sig = drop
                        .signatures
                        .get(position)
                        .map(|s| s.as_slice())
                        .unwrap_or(&[]);
                    let left = sig
                        .first()
                        .map(|t| t.words.join(" ").to_ascii_lowercase())
                        .unwrap_or_default();
                    let right = sig
                        .get(1)
                        .map(|t| t.words.join(" ").to_ascii_lowercase())
                        .unwrap_or_default();
                    let key = format!("{raw}({left},{right})");
                    // Also try matching any stored operator with this name when
                    // a signature was not supplied.
                    let removed = if sig.is_empty() {
                        let prefix = format!("{raw}(");
                        let matches: Vec<String> = self
                            .operators
                            .iter()
                            .filter(|k| k.starts_with(&prefix))
                            .cloned()
                            .collect();
                        if let Some(found) = matches.first() {
                            self.operators.remove(found)
                        } else {
                            false
                        }
                    } else {
                        self.operators.remove(&key)
                    };
                    if !removed && !drop.if_exists {
                        return Err(DbError::new(
                            "42704",
                            format!("operator {raw} does not exist"),
                        ));
                    }
                }
                Ok(QueryResult::command("DROP OPERATOR"))
            }
            DropObjectType::Transform => {
                let key = match (
                    drop.transform_type.as_ref(),
                    drop.transform_language.as_ref(),
                ) {
                    (Some(type_name), Some(language)) => {
                        transform_key(type_name, &language.value)
                    }
                    _ => (String::new(), String::new()),
                };
                if !self.transforms.remove(&key) && !drop.if_exists {
                    return Err(DbError::new(
                        "42704",
                        format!(
                            "transform for type \"{}\" and language \"{}\" does not exist",
                            key.0, key.1
                        ),
                    ));
                }
                Ok(QueryResult::command("DROP TRANSFORM"))
            }
            DropObjectType::ForeignTable => Ok(QueryResult::command("DROP FOREIGN TABLE")),
            other => Ok(QueryResult::command(match other {
                DropObjectType::Aggregate => "DROP AGGREGATE",
                DropObjectType::Statistics => "DROP STATISTICS",
                DropObjectType::Cast => "DROP CAST",
                DropObjectType::Operator => "DROP OPERATOR",
                DropObjectType::OperatorClass => "DROP OPERATOR CLASS",
                DropObjectType::OperatorFamily => "DROP OPERATOR FAMILY",
                DropObjectType::Extension => "DROP EXTENSION",
                DropObjectType::Server => "DROP SERVER",
                DropObjectType::UserMapping => "DROP USER MAPPING",
                DropObjectType::ForeignDataWrapper => "DROP FOREIGN DATA WRAPPER",
                DropObjectType::AccessMethod => "DROP ACCESS METHOD",
                DropObjectType::Collation => "DROP COLLATION",
                DropObjectType::Conversion => "DROP CONVERSION",
                DropObjectType::Transform => "DROP TRANSFORM",
                DropObjectType::EventTrigger => "DROP EVENT TRIGGER",
                DropObjectType::TextSearchConfiguration => "DROP TEXT SEARCH CONFIGURATION",
                DropObjectType::TextSearchDictionary => "DROP TEXT SEARCH DICTIONARY",
                DropObjectType::TextSearchParser => "DROP TEXT SEARCH PARSER",
                DropObjectType::TextSearchTemplate => "DROP TEXT SEARCH TEMPLATE",
                _ => "DROP OBJECT",
            })),
        }
    }

    /// Drops one schema, optionally with every object it contains.
    fn drop_schema(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let schema_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let namespace = match self.catalog.namespace(&schema_name) {
            Ok(namespace) => namespace.clone(),
            Err(_) => {
                if if_exists {
                    return Ok(());
                }
                return Err(DbError::new(
                    sqlstate::INVALID_SCHEMA_NAME,
                    format!("schema \"{schema_name}\" does not exist"),
                ));
            }
        };
        if matches!(
            namespace.name.as_str(),
            "pg_catalog" | "information_schema" | "pg_toast"
        ) || namespace.name.starts_with("pg_toast_")
        {
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop schema {} because it is required by the database system",
                    namespace.name
                ),
            ));
        }
        let mut relation_oids: Vec<Oid> = self
            .catalog
            .relations_in(namespace.oid)
            .map(|relation| relation.oid)
            .collect();
        let types: Vec<u32> = self
            .ddl
            .types
            .values()
            .filter(|entry| entry.namespace == namespace.oid.value())
            .map(|entry| entry.oid)
            .collect();
        let functions: Vec<u32> = self
            .ddl
            .functions
            .values()
            .filter(|entry| entry.entry.namespace == namespace.oid)
            .map(|entry| entry.entry.oid.value())
            .collect();
        if !relation_oids.is_empty() || !types.is_empty() || !functions.is_empty() {
            if !cascade {
                let (kind, object) = if let Some(oid) = relation_oids.first() {
                    let relation = self.catalog.relation_by_oid(*oid).map_err(catalog_error)?;
                    (
                        relation_kind_name(relation.relkind).to_owned(),
                        relation.name.clone(),
                    )
                } else if let Some(type_oid) = types.first() {
                    (
                        "type".to_owned(),
                        self.ddl
                            .types
                            .get(type_oid)
                            .map(|entry| entry.name.clone())
                            .unwrap_or_default(),
                    )
                } else {
                    (
                        "function".to_owned(),
                        functions
                            .first()
                            .and_then(|oid| self.catalog.function_by_oid(Oid::new(*oid)).ok())
                            .map(|entry| entry.name.clone())
                            .unwrap_or_default(),
                    )
                };
                return Err(DbError::new(
                    "2BP01",
                    format!(
                        "cannot drop schema {} because other objects depend on it",
                        namespace.name
                    ),
                )
                .with_detail(format!(
                    "{kind} {} depends on schema {}",
                    object, namespace.name
                ))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            loop {
                let mut added = Vec::new();
                for oid in &relation_oids {
                    for child in self.catalog.children(*oid) {
                        if !relation_oids.contains(&child.oid) && !added.contains(&child.oid) {
                            added.push(child.oid);
                        }
                    }
                }
                if added.is_empty() {
                    break;
                }
                relation_oids.extend(added);
            }
            let mut dependent_views = Vec::new();
            for oid in &relation_oids {
                for view in self.collect_view_dependents(oid.value()) {
                    if !dependent_views.contains(&view)
                        && !relation_oids
                            .iter()
                            .any(|candidate| candidate.value() == view)
                    {
                        dependent_views.push(view);
                    }
                }
            }
            for view_oid in dependent_views {
                if self.catalog.relation_by_oid(Oid::new(view_oid)).is_ok() {
                    self.drop_relation_oid(Oid::new(view_oid), snapshot, xid, command_id)?;
                }
            }
            for oid in relation_oids {
                if self.catalog.relation_by_oid(oid).is_ok() {
                    self.drop_relation_oid(oid, snapshot, xid, command_id)?;
                }
            }
            for type_oid in types {
                if self.ddl.types.contains_key(&type_oid) {
                    self.drop_type_oid(type_oid, true, snapshot, xid, command_id)?;
                }
            }
            for function_oid in functions {
                self.drop_function_oid(function_oid, snapshot, xid, command_id)?;
            }
        }
        let _ = self.catalog.drop_namespace(namespace.oid);
        let oid_position = self.system_column(PG_NAMESPACE_RELATION, "oid")?;
        let raw = namespace.oid.value();
        self.delete_system_rows(
            PG_NAMESPACE_RELATION,
            |row| row.get(oid_position) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.namespaces.remove(&namespace.oid.value());
        self.persist_ddl()?;
        Ok(())
    }

    /// Resolves a type name for DDL.
    fn resolve_type_entry(&self, name: &ObjectName) -> Result<TypeEntry, DbError> {
        let entry = match name.parts.as_slice() {
            [one] => self.catalog.type_entry(&one.value).cloned().ok(),
            [schema, one] => {
                let namespace = self.catalog.namespace(&schema.value).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{}\" does not exist", schema.value),
                    )
                })?;
                self.catalog
                    .type_in(namespace.oid, &one.value)
                    .cloned()
                    .ok()
            }
            _ => {
                return Err(DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "improper qualified name (too many dotted names)",
                ));
            }
        };
        entry.ok_or_else(|| {
            DbError::new(
                "42704",
                format!(
                    "type \"{}\" does not exist",
                    name.parts
                        .last()
                        .map(|part| part.value.clone())
                        .unwrap_or_default()
                ),
            )
        })
    }

    /// Drops a type or domain by name.
    #[allow(clippy::too_many_arguments)]
    fn drop_type_by_name(
        &mut self,
        name: &ObjectName,
        expecting_domain: bool,
        if_exists: bool,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let entry = match self.resolve_type_entry(name) {
            Ok(entry) => entry,
            Err(error) => {
                if if_exists {
                    return Ok(());
                }
                return Err(error);
            }
        };
        if entry.oid.value() < rusty_catalog::FIRST_NORMAL_OBJECT_ID.value() {
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop type {} because it is required by the database system",
                    entry.name
                ),
            ));
        }
        if let Some(meta) = self.ddl.types.get(&entry.oid.value()) {
            if expecting_domain && meta.kind != UserTypeKind::Domain {
                return Err(DbError::new(
                    "42809",
                    format!("\"{}\" is not a domain", entry.name),
                ));
            }
            if !expecting_domain && meta.kind == UserTypeKind::Domain {
                return Err(DbError::new(
                    "42809",
                    format!("\"{}\" is not a type", entry.name),
                )
                .with_hint("Use DROP DOMAIN to remove a domain.".to_owned()));
            }
        }
        self.drop_type_oid(entry.oid.value(), cascade, snapshot, xid, command_id)
    }

    /// Drops one user-defined type or domain by OID.
    fn drop_type_oid(
        &mut self,
        type_oid: u32,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let Some(meta) = self.ddl.types.get(&type_oid).cloned() else {
            return Ok(());
        };
        let entry = self
            .catalog
            .type_by_oid(Oid::new(type_oid))
            .map_err(catalog_error)?
            .clone();
        let mut dependent_columns: Vec<(u32, i16, String, String)> = Vec::new();
        for relation in self.catalog.relations() {
            if relation.is_system() {
                continue;
            }
            for attribute in relation.visible_attributes() {
                let declared = self
                    .ddl
                    .declared_types
                    .get(&(relation.oid.value(), attribute.attnum))
                    .copied()
                    .unwrap_or(attribute.type_oid.value());
                if declared == type_oid {
                    dependent_columns.push((
                        relation.oid.value(),
                        attribute.attnum,
                        relation.name.clone(),
                        attribute.name.clone(),
                    ));
                }
            }
        }
        let dependent_domains: Vec<u32> = self
            .ddl
            .types
            .values()
            .filter(|candidate| candidate.oid != type_oid && candidate.base_type == type_oid)
            .map(|candidate| candidate.oid)
            .collect();
        if (!dependent_columns.is_empty() || !dependent_domains.is_empty()) && !cascade {
            let detail = if let Some((_, _, table, column)) = dependent_columns.first() {
                format!(
                    "column {column} of table {table} depends on type {}",
                    entry.name
                )
            } else {
                let other_oid = dependent_domains.first().copied().unwrap_or(0);
                let other_name = self
                    .ddl
                    .types
                    .get(&other_oid)
                    .map(|candidate| candidate.name.clone())
                    .unwrap_or_default();
                format!("type {other_name} depends on type {}", entry.name)
            };
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop type {} because other objects depend on it",
                    entry.name
                ),
            )
            .with_detail(detail)
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        for (relation_oid, attnum, _, _) in dependent_columns {
            self.drop_column_raw(Oid::new(relation_oid), attnum, snapshot, xid, command_id)?;
        }
        for domain_oid in dependent_domains {
            if self.ddl.types.contains_key(&domain_oid) {
                self.drop_type_oid(domain_oid, true, snapshot, xid, command_id)?;
            }
        }
        if meta.relation_oid != 0
            && self
                .catalog
                .relation_by_oid(Oid::new(meta.relation_oid))
                .is_ok()
        {
            self.drop_relation_oid(Oid::new(meta.relation_oid), snapshot, xid, command_id)?;
        }
        if let Some(position) = self.system_column(PG_ENUM_RELATION, "enumtypid").ok() {
            self.delete_system_rows(
                PG_ENUM_RELATION,
                |row| row.get(position) == Some(&Datum::Oid(type_oid)),
                snapshot,
                xid,
                command_id,
            )?;
        }
        let type_position = self.system_column(PG_TYPE_RELATION, "oid")?;
        self.delete_system_rows(
            PG_TYPE_RELATION,
            |row| row.get(type_position) == Some(&Datum::Oid(type_oid)),
            snapshot,
            xid,
            command_id,
        )?;
        if meta.array_oid != 0 {
            self.delete_system_rows(
                PG_TYPE_RELATION,
                |row| row.get(type_position) == Some(&Datum::Oid(meta.array_oid)),
                snapshot,
                xid,
                command_id,
            )?;
            self.ddl.types.remove(&meta.array_oid);
            let _ = self.catalog.drop_type(Oid::new(meta.array_oid));
        }
        self.ddl.types.remove(&type_oid);
        let _ = self.catalog.drop_type(Oid::new(type_oid));
        self.persist_ddl()?;
        Ok(())
    }

    /// Drops one function or procedure.
    #[allow(clippy::too_many_arguments)]
    fn drop_function(
        &mut self,
        name: &ObjectName,
        signature: Option<&[TypeName]>,
        if_exists: bool,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let function_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let namespace_oid = if name.parts.len() == 2 {
            Some(
                self.catalog
                    .namespace(&name.parts[0].value)
                    .map_err(|_| {
                        DbError::new(
                            sqlstate::INVALID_SCHEMA_NAME,
                            format!("schema \"{}\" does not exist", name.parts[0].value),
                        )
                    })?
                    .oid,
            )
        } else {
            None
        };
        let mut arg_types = Vec::new();
        if let Some(signature) = signature {
            for type_name in signature {
                let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                arg_types.push(Oid::new(exec_oid));
            }
        }
        let has_signature = signature.is_some_and(|signature| !signature.is_empty());
        let candidates: Vec<FunctionEntry> = self
            .catalog
            .functions()
            .filter(|entry| {
                entry.name == function_name
                    && namespace_oid.is_none_or(|namespace| entry.namespace == namespace)
                    && (!has_signature || entry.arg_types == arg_types)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            if if_exists {
                return Ok(());
            }
            return Err(DbError::new(
                sqlstate::UNDEFINED_FUNCTION,
                format!("could not find a function named \"{function_name}\""),
            ));
        }
        if candidates.len() > 1 && !has_signature {
            return Err(DbError::new(
                "42725",
                format!("function name \"{function_name}\" is not unique"),
            )
            .with_hint("Specify the argument list to select the function unambiguously."));
        }
        let _ = cascade;
        for candidate in candidates {
            self.drop_function_oid(candidate.oid.value(), snapshot, xid, command_id)?;
        }
        Ok(())
    }

    fn drop_function_oid(
        &mut self,
        oid: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let position = self.system_column(PG_PROC_RELATION, "oid")?;
        let raw = Oid::new(oid);
        self.delete_system_rows(
            PG_PROC_RELATION,
            |row| row.get(position) == Some(&Datum::Oid(oid)),
            snapshot,
            xid,
            command_id,
        )?;
        let _ = raw;
        self.ddl.functions.remove(&oid);
        let _ = self.catalog.drop_function(Oid::new(oid));
        self.persist_ddl()?;
        Ok(())
    }

    /// Removes one aggregate, resolving an optional argument list to pick
    /// between same-named overloads.
    fn drop_aggregate(
        &mut self,
        name: &ObjectName,
        signature: Option<&[TypeName]>,
        if_exists: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let aggregate_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let namespace_oid = if name.parts.len() == 2 {
            Some(
                self.catalog
                    .namespace(&name.parts[0].value)
                    .map_err(|_| {
                        DbError::new(
                            sqlstate::INVALID_SCHEMA_NAME,
                            format!("schema \"{}\" does not exist", name.parts[0].value),
                        )
                    })?
                    .oid,
            )
        } else {
            None
        };
        let mut arg_types = Vec::new();
        if let Some(signature) = signature {
            for type_name in signature {
                let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                arg_types.push(Oid::new(exec_oid));
            }
        }
        let has_signature = signature.is_some_and(|signature| !signature.is_empty());
        let candidates: Vec<FunctionEntry> = self
            .catalog
            .functions()
            .filter(|entry| {
                entry.kind == FunctionKind::Aggregate
                    && entry.name == aggregate_name
                    && namespace_oid.is_none_or(|namespace| entry.namespace == namespace)
                    && (!has_signature || entry.arg_types == arg_types)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            if if_exists {
                return Ok(());
            }
            return Err(DbError::new(
                "42704",
                format!("aggregate \"{aggregate_name}\" does not exist"),
            ));
        }
        if candidates.len() > 1 && !has_signature {
            return Err(DbError::new(
                "42725",
                format!("aggregate name \"{aggregate_name}\" is not unique"),
            ));
        }
        for candidate in candidates {
            self.drop_function_oid(candidate.oid.value(), snapshot, xid, command_id)?;
        }
        Ok(())
    }

    /// Drops one database.
    fn drop_database(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        current_database: &str,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let database_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let database = match self.catalog.database(&database_name) {
            Ok(database) => database.clone(),
            Err(_) => {
                if if_exists {
                    return Ok(());
                }
                return Err(DbError::new(
                    sqlstate::INVALID_CATALOG_NAME,
                    format!("database \"{database_name}\" does not exist"),
                ));
            }
        };
        if database.name == current_database {
            return Err(DbError::new(
                "55006",
                "cannot drop the currently open database",
            ));
        }
        if database.is_template {
            return Err(DbError::new("42809", "cannot drop a template database"));
        }
        let oid_position = self.system_column(PG_DATABASE_RELATION, "oid")?;
        self.delete_system_rows(
            PG_DATABASE_RELATION,
            |row| row.get(oid_position) == Some(&Datum::Oid(database.oid.value())),
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.databases.remove(&database.oid.value());
        let _ = self.catalog.drop_database(database.oid);
        self.persist_ddl()?;
        Ok(())
    }

    /// Drops one role.
    fn drop_role(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        current_user: &str,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let role_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let role = match self.catalog.role(&role_name) {
            Ok(role) => role.clone(),
            Err(_) => {
                if if_exists {
                    return Ok(());
                }
                return Err(DbError::new(
                    "42704",
                    format!("role \"{role_name}\" does not exist"),
                ));
            }
        };
        if role_name == current_user {
            return Err(DbError::new("55006", "current user cannot be dropped"));
        }
        let mut dependent: Option<String> = None;
        for relation in self.catalog.relations() {
            if relation.owner == role.oid {
                dependent = Some(format!(
                    "owner of {} {}",
                    relation_kind_name(relation.relkind),
                    relation.name
                ));
                break;
            }
        }
        if dependent.is_none() {
            for namespace in self.catalog.namespaces() {
                if namespace.owner == role.oid {
                    dependent = Some(format!("owner of schema {}", namespace.name));
                    break;
                }
            }
        }
        if dependent.is_none() {
            for database in self.catalog.databases() {
                if database.owner == role.oid {
                    dependent = Some(format!("owner of database {}", database.name));
                    break;
                }
            }
        }
        if dependent.is_none() {
            for entry in self.ddl.types.values() {
                if entry.owner == role.oid.value() {
                    dependent = Some(format!("owner of type {}", entry.name));
                    break;
                }
            }
        }
        if dependent.is_none() {
            for entry in self.ddl.functions.values() {
                if entry.entry.owner == role.oid {
                    dependent = Some(format!("owner of function {}", entry.entry.name));
                    break;
                }
            }
        }
        if let Some(detail) = dependent {
            return Err(DbError::new(
                "2BP01",
                format!(
                    "role \"{}\" cannot be dropped because some objects depend on it",
                    role.name
                ),
            )
            .with_detail(detail));
        }
        let oid_position = self.system_column(PG_AUTHID_RELATION, "oid")?;
        self.delete_system_rows(
            PG_AUTHID_RELATION,
            |row| row.get(oid_position) == Some(&Datum::Oid(role.oid.value())),
            snapshot,
            xid,
            command_id,
        )?;
        let roleid = self.system_column(rusty_catalog::PG_AUTH_MEMBERS_RELATION, "roleid")?;
        let member = self.system_column(rusty_catalog::PG_AUTH_MEMBERS_RELATION, "member")?;
        let raw = role.oid.value();
        self.delete_system_rows(
            rusty_catalog::PG_AUTH_MEMBERS_RELATION,
            |row| {
                row.get(roleid) == Some(&Datum::Oid(raw))
                    || row.get(member) == Some(&Datum::Oid(raw))
            },
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.roles.remove(&role.oid.value());
        let _ = self.catalog.drop_role(role.oid);
        self.persist_ddl()?;
        Ok(())
    }

    /// Drops one language.
    fn drop_language(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let language_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if matches!(language_name.as_str(), "internal" | "c" | "sql") {
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop language {language_name} because it is required by the database system"
                ),
            ));
        }
        let language_position = self.system_column(PG_LANGUAGE_RELATION, "lanname")?;
        let oid_position = self.system_column(PG_LANGUAGE_RELATION, "oid")?;
        let existing = self
            .system_rows(PG_LANGUAGE_RELATION, snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, language_position) == Some(&language_name));
        let Some(row) = existing else {
            if if_exists {
                return Ok(());
            }
            return Err(DbError::new(
                "42704",
                format!("language \"{language_name}\" does not exist"),
            ));
        };
        let language_oid = row_oid(&row, oid_position).unwrap_or(0);
        let dependents: Vec<u32> = self
            .ddl
            .functions
            .values()
            .filter(|entry| entry.language == language_name)
            .map(|entry| entry.entry.oid.value())
            .collect();
        if !dependents.is_empty() && !cascade {
            return Err(DbError::new(
                "2BP01",
                format!("cannot drop language {language_name} because other objects depend on it"),
            )
            .with_detail("functions depend on language".to_owned())
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        for function_oid in dependents {
            self.drop_function_oid(function_oid, snapshot, xid, command_id)?;
        }
        self.delete_system_rows(
            PG_LANGUAGE_RELATION,
            |candidate| candidate.get(oid_position) == Some(&Datum::Oid(language_oid)),
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.languages.remove(&language_oid);
        self.persist_ddl()?;
        Ok(())
    }

    /// Drops one tablespace.
    fn drop_tablespace(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        _cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let tablespace_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if matches!(tablespace_name.as_str(), "pg_default" | "pg_global") {
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot drop tablespace {tablespace_name} because it is required by the database system"
                ),
            ));
        }
        let name_position = self.system_column(PG_TABLESPACE_RELATION, "spcname")?;
        let oid_position = self.system_column(PG_TABLESPACE_RELATION, "oid")?;
        let existing = self
            .system_rows(PG_TABLESPACE_RELATION, snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, name_position) == Some(&tablespace_name));
        let Some(row) = existing else {
            if if_exists {
                return Ok(());
            }
            return Err(DbError::new(
                "42704",
                format!("tablespace \"{tablespace_name}\" does not exist"),
            ));
        };
        let tablespace_oid = row_oid(&row, oid_position).unwrap_or(0);
        for relation in self.catalog.relations() {
            if relation.options.tablespace.value() == tablespace_oid {
                return Err(DbError::new(
                    "2BP01",
                    format!(
                        "cannot drop tablespace {tablespace_name} because other objects depend on it"
                    ),
                )
                .with_detail(format!("table {} depends on tablespace {}", relation.name, tablespace_name))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
        }
        self.delete_system_rows(
            PG_TABLESPACE_RELATION,
            |candidate| candidate.get(oid_position) == Some(&Datum::Oid(tablespace_oid)),
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.tablespaces.remove(&tablespace_oid);
        self.persist_ddl()?;
        Ok(())
    }

    /// Drops one row-level security policy.
    fn drop_policy(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        _cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let policy_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let policy = self
            .ddl
            .policies
            .values()
            .find(|policy| policy.name == policy_name)
            .cloned();
        let Some(policy) = policy else {
            if if_exists {
                return Ok(());
            }
            return Err(DbError::new(
                "42704",
                format!("policy \"{policy_name}\" does not exist"),
            ));
        };
        let position = self.system_column(PG_POLICY_RELATION, "oid")?;
        self.delete_system_rows(
            PG_POLICY_RELATION,
            |row| row.get(position) == Some(&Datum::Oid(policy.oid)),
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.policies.remove(&policy.oid);
        self.persist_ddl()?;
        Ok(())
    }

    /// Drops one trigger.
    #[allow(clippy::too_many_arguments)]
    fn drop_trigger(
        &mut self,
        name: &ObjectName,
        on_object: Option<&ObjectName>,
        if_exists: bool,
        _cascade: bool,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let trigger_name = name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let relation_oid = match on_object {
            Some(table) => self
                .resolve_relation(table)
                .ok()
                .map(|relation| relation.oid.value()),
            None => None,
        };
        let trigger = self
            .ddl
            .triggers
            .values()
            .find(|trigger| {
                trigger.name == trigger_name
                    && relation_oid.is_none_or(|oid| trigger.relation == oid)
            })
            .cloned();
        let Some(trigger) = trigger else {
            if if_exists {
                return Ok(());
            }
            return Err(DbError::new(
                "42704",
                format!("trigger \"{trigger_name}\" does not exist"),
            ));
        };
        let position = self.system_column(PG_TRIGGER_RELATION, "oid")?;
        self.delete_system_rows(
            PG_TRIGGER_RELATION,
            |row| row.get(position) == Some(&Datum::Oid(trigger.oid)),
            snapshot,
            xid,
            command_id,
        )?;
        self.ddl.triggers.remove(&trigger.oid);
        self.persist_ddl()?;
        Ok(())
    }

    /// Returns the OID of a tablespace by name.
    fn tablespace_oid(&mut self, name: &str) -> Result<u32, DbError> {
        if let Some(meta) = self.ddl.tablespaces.values().find(|meta| meta.name == name) {
            return Ok(meta.oid);
        }
        match name {
            "pg_default" => Ok(1663),
            "pg_global" => Ok(1664),
            _ => Err(DbError::new(
                "42704",
                format!("tablespace \"{name}\" does not exist"),
            )),
        }
    }

    // -----------------------------------------------------------------------
    // Schema DDL
    // -----------------------------------------------------------------------

    fn create_schema(
        &mut self,
        create: &CreateSchemaStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let name = match (&create.name, &create.authorization) {
            (Some(name), _) => name.value.clone(),
            (None, Some(authorization)) => authorization.value.clone(),
            (None, None) => {
                return Err(DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "CREATE SCHEMA requires a schema name",
                ));
            }
        };
        let owner = match &create.authorization {
            Some(authorization) => self.require_role_oid(&authorization.value)?,
            None => self.owner_oid(user),
        };
        if self.catalog.namespace(&name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE SCHEMA"));
            }
            return Err(DbError::new(
                "42P06",
                format!("schema \"{name}\" already exists"),
            ));
        }
        let oid = self
            .catalog
            .create_namespace(&name, owner)
            .map_err(|error| match error {
                CatalogError::Duplicate(_) => {
                    DbError::new("42P06", format!("schema \"{name}\" already exists"))
                }
                other => catalog_error(other),
            })?;
        let namespace = self
            .catalog
            .namespace_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        self.insert_namespace_row(&namespace, xid, command_id)?;
        self.ddl.namespaces.insert(
            oid.value(),
            NamespaceMeta {
                oid: oid.value(),
                name: namespace.name.clone(),
                owner: owner.value(),
            },
        );
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE SCHEMA"))
    }

    fn alter_schema(
        &mut self,
        alter: &AlterSchemaStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let namespace = self
            .catalog
            .namespace(&alter.name.value)
            .map_err(|_| {
                DbError::new(
                    sqlstate::INVALID_SCHEMA_NAME,
                    format!("schema \"{}\" does not exist", alter.name.value),
                )
            })?
            .clone();
        match &alter.action {
            AlterSchemaAction::RenameTo(new) => {
                if self.catalog.namespace(&new.value).is_ok() {
                    return Err(DbError::new(
                        "42P06",
                        format!("schema \"{}\" already exists", new.value),
                    ));
                }
                let mut updated = namespace.clone();
                updated.name = new.value.clone();
                self.catalog
                    .replace_namespace(updated)
                    .map_err(catalog_error)?;
                if let Some(meta) = self.ddl.namespaces.get_mut(&namespace.oid.value()) {
                    meta.name = new.value.clone();
                }
            }
            AlterSchemaAction::OwnerTo(role) => {
                let owner = self.require_role_oid(&role.value)?;
                let mut updated = namespace.clone();
                updated.owner = owner;
                self.catalog
                    .replace_namespace(updated)
                    .map_err(catalog_error)?;
                if let Some(meta) = self.ddl.namespaces.get_mut(&namespace.oid.value()) {
                    meta.owner = owner.value();
                }
            }
        }
        let updated = self
            .catalog
            .namespace_by_oid(namespace.oid)
            .map_err(catalog_error)?
            .clone();
        self.delete_system_row_by_oid(
            PG_NAMESPACE_RELATION,
            namespace.oid.value(),
            snapshot,
            xid,
            command_id,
        )?;
        self.insert_namespace_row(&updated, xid, command_id)?;
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER SCHEMA"))
    }

    fn insert_namespace_row(
        &mut self,
        namespace: &Namespace,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        self.insert_system_row(
            PG_NAMESPACE_RELATION,
            &[
                ("oid", Datum::Oid(namespace.oid.value())),
                ("nspname", Datum::Text(namespace.name.clone())),
                ("nspowner", Datum::Oid(namespace.owner.value())),
            ],
            xid,
            command_id,
        )
    }

    /// Deletes the row of an OID-keyed system catalog by its first column.
    fn delete_system_row_by_oid(
        &mut self,
        relation_oid: Oid,
        oid: u32,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let oid_position = self.system_column(relation_oid, "oid")?;
        self.delete_system_rows(
            relation_oid,
            |row| row.get(oid_position) == Some(&Datum::Oid(oid)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Type and domain DDL
    // -----------------------------------------------------------------------

    fn create_type(
        &mut self,
        create: &CreateTypeStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if self.catalog.type_in(namespace, &name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE TYPE"));
            }
            return Err(DbError::new(
                "42710",
                format!("type \"{name}\" already exists"),
            ));
        }
        let owner = self.owner_oid(user);
        let (kind, category, typlen, typbyval) = if !create.labels.is_empty() {
            for (index, label) in create.labels.iter().enumerate() {
                if create.labels[..index].contains(label) {
                    return Err(DbError::new(
                        "42710",
                        format!("enum label \"{label}\" already exists"),
                    ));
                }
            }
            (UserTypeKind::Enum, 'E', 4, true)
        } else if !create.attributes.is_empty() {
            (UserTypeKind::Composite, 'C', -1, false)
        } else {
            return Err(DbError::feature_not_supported(
                "CREATE TYPE without AS ENUM or AS (...) attributes",
            ));
        };
        let type_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let array_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut attributes = Vec::new();
        let mut relation_oid = 0u32;
        if kind == UserTypeKind::Composite {
            let backing_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
            let mut relation =
                Relation::new(backing_oid, &name, namespace, RelKind::CompositeType, owner)
                    .map_err(catalog_error)?;
            for column in &create.attributes {
                let attnum = next_attnum(&relation.columns);
                let (attribute, declared) = self.build_column_attribute(column, attnum, &name)?;
                if let Some(declared) = declared {
                    self.ddl
                        .declared_types
                        .insert((backing_oid.value(), attnum), declared);
                }
                attributes.push(TypeAttribute {
                    name: attribute.name.clone(),
                    type_oid: attribute.type_oid.value(),
                    not_null: attribute.not_null,
                });
                relation.columns.push(attribute);
            }
            self.catalog.add_relation(relation).map_err(catalog_error)?;
            self.write_relation_rows(backing_oid, xid, command_id)?;
            relation_oid = backing_oid.value();
        }
        let meta = TypeMeta {
            oid: type_oid.value(),
            name: name.clone(),
            namespace: namespace.value(),
            owner: owner.value(),
            kind,
            typlen,
            typbyval,
            category,
            array_oid: array_oid.value(),
            element_oid: 0,
            base_type: 0,
            not_null: false,
            default_expr: None,
            labels: create.labels.clone(),
            attributes,
            checks: Vec::new(),
            relation_oid,
        };
        let category_enum = TypeCategory::from_code(category).unwrap_or(TypeCategory::User);
        let entry = TypeEntry::new(type_oid, &name, namespace, typlen, typbyval, category_enum)
            .map_err(catalog_error)?
            .with_array(array_oid);
        self.catalog.add_type(entry).map_err(catalog_error)?;
        let array_meta = TypeMeta {
            oid: array_oid.value(),
            name: format!("_{name}"),
            namespace: namespace.value(),
            owner: owner.value(),
            kind: UserTypeKind::Base,
            typlen: -1,
            typbyval: false,
            category: 'A',
            array_oid: 0,
            element_oid: type_oid.value(),
            base_type: 0,
            not_null: false,
            default_expr: None,
            labels: Vec::new(),
            attributes: Vec::new(),
            checks: Vec::new(),
            relation_oid: 0,
        };
        self.catalog
            .add_type(
                TypeEntry::array(array_oid, format!("_{name}"), namespace, type_oid)
                    .map_err(catalog_error)?,
            )
            .map_err(catalog_error)?;
        self.insert_type_row(&meta, xid, command_id)?;
        self.insert_type_row(&array_meta, xid, command_id)?;
        self.write_enum_rows(type_oid.value(), &create.labels, xid, command_id)?;
        self.ddl.types.insert(type_oid.value(), meta);
        self.ddl.types.insert(array_oid.value(), array_meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE TYPE"))
    }

    fn create_domain(
        &mut self,
        create: &CreateDomainStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if self.catalog.type_in(namespace, &name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE DOMAIN"));
            }
            return Err(DbError::new(
                "42710",
                format!("type \"{name}\" already exists"),
            ));
        }
        let (base_declared, _base_exec) = self.resolve_declared_type(&create.type_name.words)?;
        let owner = self.owner_oid(user);
        let mut not_null = false;
        let mut default_expr = create.default.as_ref().map(rusty_sql::deparse_expr);
        let mut checks = Vec::new();
        for constraint in &create.constraints {
            match &constraint.kind {
                ColumnConstraintKind::NotNull => not_null = true,
                ColumnConstraintKind::Null => {}
                ColumnConstraintKind::Default(expr) => {
                    default_expr = Some(rusty_sql::deparse_expr(expr));
                }
                ColumnConstraintKind::Check(expression) => {
                    let base_name = format!("{name}_check");
                    let check_name = match &constraint.name {
                        Some(explicit) => explicit.value.clone(),
                        None if checks.is_empty() => base_name,
                        None => format!("{name}_check{}", checks.len()),
                    };
                    checks.push(DomainCheck {
                        name: check_name,
                        expr: rusty_sql::deparse_expr(expression),
                    });
                }
                other => {
                    return Err(DbError::feature_not_supported(&format!(
                        "domain constraint {}",
                        constraint_name(other)
                    )));
                }
            }
        }
        let type_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let type_oid_value = type_oid.value();
        let array_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let (typlen, typbyval, category) = match self.catalog.type_by_oid(Oid::new(base_declared)) {
            Ok(base) => {
                let meta_category = self
                    .ddl
                    .types
                    .get(&base.oid.value())
                    .map(|meta| meta.category)
                    .unwrap_or_else(|| base.category.code());
                (base.typlen, base.typbyval, meta_category)
            }
            Err(_) => (-1, false, 'U'),
        };
        let meta = TypeMeta {
            oid: type_oid_value,
            name: name.clone(),
            namespace: namespace.value(),
            owner: owner.value(),
            kind: UserTypeKind::Domain,
            typlen,
            typbyval,
            category,
            array_oid: array_oid.value(),
            element_oid: 0,
            base_type: base_declared,
            not_null,
            default_expr: default_expr.take(),
            labels: Vec::new(),
            attributes: Vec::new(),
            checks,
            relation_oid: 0,
        };
        let category_enum = TypeCategory::from_code(category).unwrap_or(TypeCategory::User);
        let entry = TypeEntry::new(type_oid, &name, namespace, typlen, typbyval, category_enum)
            .map_err(catalog_error)?
            .with_array(array_oid);
        self.catalog.add_type(entry).map_err(catalog_error)?;
        let array_meta = TypeMeta {
            oid: array_oid.value(),
            name: format!("_{name}"),
            namespace: namespace.value(),
            owner: owner.value(),
            kind: UserTypeKind::Base,
            typlen: -1,
            typbyval: false,
            category: 'A',
            array_oid: 0,
            element_oid: type_oid.value(),
            base_type: 0,
            not_null: false,
            default_expr: None,
            labels: Vec::new(),
            attributes: Vec::new(),
            checks: Vec::new(),
            relation_oid: 0,
        };
        self.catalog
            .add_type(
                TypeEntry::array(array_oid, format!("_{name}"), namespace, type_oid)
                    .map_err(catalog_error)?,
            )
            .map_err(catalog_error)?;
        self.insert_type_row(&meta, xid, command_id)?;
        self.insert_type_row(&array_meta, xid, command_id)?;
        self.ddl.types.insert(type_oid_value, meta);
        self.ddl.types.insert(array_oid.value(), array_meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE DOMAIN"))
    }

    fn alter_domain(
        &mut self,
        alter: &AlterDomainStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let entry = self.resolve_type_entry(&alter.name)?;
        let type_oid = entry.oid.value();
        let Some(mut meta) = self.ddl.types.get(&type_oid).cloned() else {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a domain", entry.name),
            ));
        };
        if meta.kind != UserTypeKind::Domain {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a domain", meta.name),
            ));
        }
        match &alter.action {
            AlterDomainAction::SetDefault(expression) => {
                meta.default_expr = Some(rusty_sql::deparse_expr(expression));
            }
            AlterDomainAction::DropDefault => {
                meta.default_expr = None;
            }
            AlterDomainAction::SetNotNull => {
                self.validate_domain_not_null(
                    &meta,
                    snapshot,
                    xid,
                )?;
                meta.not_null = true;
            }
            AlterDomainAction::DropNotNull => {
                meta.not_null = false;
            }
            AlterDomainAction::AddConstraint {
                name,
                expression,
                not_valid,
            } => {
                let check_name = match name {
                    Some(explicit) => {
                        if meta.checks.iter().any(|check| check.name == explicit.value) {
                            return Err(DbError::new(
                                "42710",
                                format!(
                                    "constraint \"{}\" for domain \"{}\" already exists",
                                    explicit.value, meta.name
                                ),
                            ));
                        }
                        explicit.value.clone()
                    }
                    None => {
                        let base = format!("{}_check", meta.name);
                        if !meta.checks.iter().any(|check| check.name == base) {
                            base
                        } else {
                            let mut index = meta.checks.len();
                            loop {
                                let candidate = format!("{}_check{}", meta.name, index);
                                if !meta.checks.iter().any(|check| check.name == candidate) {
                                    break candidate;
                                }
                                index += 1;
                            }
                        }
                    }
                };
                let expression = rusty_sql::deparse_expr(expression);
                if !*not_valid {
                    self.validate_domain_check(
                        &meta,
                        &check_name,
                        &expression,
                        snapshot,
                        xid,
                    )?;
                }
                meta.checks.push(DomainCheck {
                    name: check_name,
                    expr: expression,
                });
            }
            AlterDomainAction::DropConstraint {
                if_exists,
                name,
                cascade: _,
            } => {
                if let Some(position) = meta
                    .checks
                    .iter()
                    .position(|check| check.name == name.value)
                {
                    meta.checks.remove(position);
                } else if *if_exists {
                    return Ok(QueryResult::command("ALTER DOMAIN"));
                } else {
                    return Err(DbError::new(
                        "42704",
                        format!(
                            "constraint \"{}\" of domain \"{}\" does not exist",
                            name.value, meta.name
                        ),
                    ));
                }
            }
            AlterDomainAction::RenameConstraint { old, new } => {
                let Some(position) = meta
                    .checks
                    .iter()
                    .position(|check| check.name == old.value)
                else {
                    return Err(DbError::new(
                        "42704",
                        format!(
                            "constraint \"{}\" of domain \"{}\" does not exist",
                            old.value, meta.name
                        ),
                    ));
                };
                if meta.checks.iter().any(|check| check.name == new.value) {
                    return Err(DbError::new(
                        "42710",
                        format!(
                            "constraint \"{}\" for domain \"{}\" already exists",
                            new.value, meta.name
                        ),
                    ));
                }
                meta.checks[position].name = new.value.clone();
            }
            AlterDomainAction::ValidateConstraint(name) => {
                let Some(check) = meta
                    .checks
                    .iter()
                    .find(|check| check.name == name.value)
                    .cloned()
                else {
                    return Err(DbError::new(
                        "42704",
                        format!(
                            "constraint \"{}\" of domain \"{}\" does not exist",
                            name.value, meta.name
                        ),
                    ));
                };
                self.validate_domain_check(&meta, &check.name, &check.expr, snapshot, xid)?;
            }
            AlterDomainAction::OwnerTo(role) => {
                meta.owner = self.require_role_oid(&role.value)?.value();
            }
            AlterDomainAction::SetSchema(schema) => {
                let namespace = self.catalog.namespace(&schema.value).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{}\" does not exist", schema.value),
                    )
                })?;
                meta.namespace = namespace.oid.value();
            }
        }
        self.ddl.types.insert(type_oid, meta.clone());
        self.update_type_row(&meta, snapshot, xid, command_id)?;
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER DOMAIN"))
    }

    /// Returns the relation columns whose declared type is a domain or is
    /// derived from it.
    fn domain_column_positions(&self, domain_oid: u32) -> Vec<(Oid, Vec<usize>)> {
        let mut targets = Vec::new();
        for relation in self.catalog.relations() {
            if relation.is_system() {
                continue;
            }
            let mut positions = Vec::new();
            for (position, attribute) in relation.visible_attributes().enumerate() {
                let Some(&declared) = self
                    .ddl
                    .declared_types
                    .get(&(relation.oid.value(), attribute.attnum))
                else {
                    continue;
                };
                let mut current = declared;
                for _ in 0..32 {
                    if current == domain_oid {
                        positions.push(position);
                        break;
                    }
                    let Some(meta) = self.ddl.types.get(&current) else {
                        break;
                    };
                    if meta.kind != UserTypeKind::Domain
                        || meta.base_type == 0
                        || meta.base_type == current
                    {
                        break;
                    }
                    current = meta.base_type;
                }
            }
            if !positions.is_empty() {
                targets.push((relation.oid, positions));
            }
        }
        targets
    }

    /// Validates existing rows against one domain `CHECK` constraint.
    fn validate_domain_check(
        &mut self,
        meta: &TypeMeta,
        check_name: &str,
        expression: &str,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<(), DbError> {
        let targets = self.domain_column_positions(meta.oid);
        for (relation_oid, positions) in targets {
            let rows =
                self.relation_rows_for_index(relation_oid, snapshot, xid)?;
            for (values, _, _) in rows {
                for position in &positions {
                    let value = values
                        .get(*position)
                        .cloned()
                        .unwrap_or(Datum::Null);
                    if !evaluate_check_expression(
                        expression,
                        &["value".to_owned()],
                        &[value],
                        check_name,
                    )? {
                        return Err(DbError::new(
                            "23514",
                            format!(
                                "value for domain {} violates check constraint \"{}\"",
                                meta.name, check_name
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Validates existing rows against a domain's `NOT NULL` constraint.
    fn validate_domain_not_null(
        &mut self,
        meta: &TypeMeta,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<(), DbError> {
        let targets = self.domain_column_positions(meta.oid);
        for (relation_oid, positions) in targets {
            let rows =
                self.relation_rows_for_index(relation_oid, snapshot, xid)?;
            for (values, _, _) in rows {
                for position in &positions {
                    if values.get(*position).is_none_or(Datum::is_null) {
                        return Err(DbError::new(
                            "23502",
                            format!("domain {} does not allow null values", meta.name),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn insert_type_row(
        &mut self,
        meta: &TypeMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let typtype = match meta.kind {
            UserTypeKind::Enum => "e",
            UserTypeKind::Composite => "c",
            UserTypeKind::Domain => "d",
            UserTypeKind::Base => "b",
        };
        self.insert_system_row(
            PG_TYPE_RELATION,
            &[
                ("oid", Datum::Oid(meta.oid)),
                ("typname", Datum::Text(meta.name.clone())),
                ("typnamespace", Datum::Oid(meta.namespace)),
                ("typlen", Datum::Int2(meta.typlen)),
                ("typbyval", Datum::Bool(meta.typbyval)),
                ("typcategory", Datum::Text(meta.category.to_string())),
                ("typarray", Datum::Oid(meta.array_oid)),
                ("typelem", Datum::Oid(meta.element_oid)),
                ("typtype", Datum::Text(typtype.to_owned())),
                ("typowner", Datum::Oid(meta.owner)),
                ("typbasetype", Datum::Oid(meta.base_type)),
                ("typnotnull", Datum::Bool(meta.not_null)),
                (
                    "typdefault",
                    meta.default_expr
                        .as_ref()
                        .map_or(Datum::Null, |text| Datum::Text(text.clone())),
                ),
                ("typrelid", Datum::Oid(meta.relation_oid)),
            ],
            xid,
            command_id,
        )
    }

    fn update_type_row(
        &mut self,
        meta: &TypeMeta,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        self.delete_system_row_by_oid(PG_TYPE_RELATION, meta.oid, snapshot, xid, command_id)?;
        self.insert_type_row(meta, xid, command_id)
    }

    fn write_enum_rows(
        &mut self,
        type_oid: u32,
        labels: &[String],
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let snapshot = self.snapshot(command_id);
        let enum_type_position = self.system_column(PG_ENUM_RELATION, "enumtypid")?;
        self.delete_system_rows(
            PG_ENUM_RELATION,
            |row| row.get(enum_type_position) == Some(&Datum::Oid(type_oid)),
            &snapshot,
            xid,
            command_id,
        )?;
        for (index, label) in labels.iter().enumerate() {
            let row_oid = self.catalog.allocate_oid().map_err(catalog_error)?;
            self.insert_system_row(
                PG_ENUM_RELATION,
                &[
                    ("oid", Datum::Oid(row_oid.value())),
                    ("enumtypid", Datum::Oid(type_oid)),
                    ("enumsortorder", Datum::Float4((index as f32) + 1.0)),
                    ("enumlabel", Datum::Text(label.clone())),
                ],
                xid,
                command_id,
            )?;
        }
        Ok(())
    }

    fn alter_type(
        &mut self,
        alter: &AlterTypeStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let entry = self.resolve_type_entry(&alter.name)?;
        let type_oid = entry.oid.value();
        if type_oid < rusty_catalog::FIRST_NORMAL_OBJECT_ID.value() {
            return Err(DbError::new(
                "2BP01",
                format!(
                    "cannot alter type {} because it is required by the database system",
                    entry.name
                ),
            ));
        }
        let mut meta = self.ddl.types.get(&type_oid).cloned().ok_or_else(|| {
            DbError::new("42704", format!("type \"{}\" does not exist", entry.name))
        })?;
        let mut renamed_to = None;
        match &alter.action {
            AlterTypeAction::AddValue {
                if_not_exists,
                value,
                position,
            } => {
                if meta.kind != UserTypeKind::Enum {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not an enum", meta.name),
                    ));
                }
                if meta.labels.contains(value) {
                    if *if_not_exists {
                        return Ok(QueryResult::command("ALTER TYPE"));
                    }
                    return Err(DbError::new(
                        "42710",
                        format!("enum label \"{value}\" already exists"),
                    ));
                }
                match position {
                    Some((before, neighbour)) => {
                        let Some(index) = meta.labels.iter().position(|label| label == neighbour)
                        else {
                            return Err(DbError::new(
                                "22023",
                                format!("\"{neighbour}\" is not an existing enum label"),
                            ));
                        };
                        let index = if *before { index } else { index + 1 };
                        meta.labels.insert(index, value.clone());
                    }
                    None => meta.labels.push(value.clone()),
                }
            }
            AlterTypeAction::RenameValue { old, new } => {
                if meta.kind != UserTypeKind::Enum {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not an enum", meta.name),
                    ));
                }
                let Some(index) = meta.labels.iter().position(|label| label == old) else {
                    return Err(DbError::new(
                        "22023",
                        format!("\"{old}\" is not an existing enum label"),
                    ));
                };
                if meta.labels.contains(new) {
                    return Err(DbError::new(
                        "42710",
                        format!("enum label \"{new}\" already exists"),
                    ));
                }
                meta.labels[index] = new.clone();
            }
            AlterTypeAction::RenameTo(new) => {
                let existing = self.catalog.type_in(Oid::new(meta.namespace), &new.value);
                if existing.is_ok() {
                    return Err(DbError::new(
                        "42710",
                        format!("type \"{}\" already exists", new.value),
                    ));
                }
                let old_name = meta.name.clone();
                meta.name = new.value.clone();
                renamed_to = Some((old_name, new.value.clone()));
            }
            AlterTypeAction::OwnerTo(role) => {
                meta.owner = self.require_role_oid(&role.value)?.value();
            }
            AlterTypeAction::SetSchema(schema) => {
                let namespace = self.catalog.namespace(&schema.value).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{}\" does not exist", schema.value),
                    )
                })?;
                meta.namespace = namespace.oid.value();
            }
            AlterTypeAction::AddAttribute { name, type_name } => {
                if meta.kind != UserTypeKind::Composite {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a composite type", meta.name),
                    ));
                }
                let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                if meta.attributes.iter().any(|attr| attr.name == name.value) {
                    return Err(DbError::new(
                        "42701",
                        format!(
                            "attribute \"{}\" of type \"{}\" already exists",
                            name.value, meta.name
                        ),
                    ));
                }
                meta.attributes.push(TypeAttribute {
                    name: name.value.clone(),
                    type_oid: exec_oid,
                    not_null: false,
                });
            }
            AlterTypeAction::DropAttribute { if_exists, name } => {
                if meta.kind != UserTypeKind::Composite {
                    return Err(DbError::new(
                        "42809",
                        format!("\"{}\" is not a composite type", meta.name),
                    ));
                }
                match meta
                    .attributes
                    .iter()
                    .position(|attr| attr.name == name.value)
                {
                    Some(position) => {
                        meta.attributes.remove(position);
                    }
                    None if *if_exists => {}
                    None => {
                        return Err(DbError::new(
                            "42703",
                            format!(
                                "attribute \"{}\" of type \"{}\" does not exist",
                                name.value, meta.name
                            ),
                        ));
                    }
                }
            }
            AlterTypeAction::RenameAttribute { old, new } => {
                let Some(attribute) = meta
                    .attributes
                    .iter_mut()
                    .find(|attr| attr.name == old.value)
                else {
                    return Err(DbError::new(
                        "42703",
                        format!(
                            "attribute \"{}\" of type \"{}\" does not exist",
                            old.value, meta.name
                        ),
                    ));
                };
                attribute.name = new.value.clone();
            }
            AlterTypeAction::AlterAttribute { name, type_name } => {
                let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                let Some(attribute) = meta
                    .attributes
                    .iter_mut()
                    .find(|attr| attr.name == name.value)
                else {
                    return Err(DbError::new(
                        "42703",
                        format!(
                            "attribute \"{}\" of type \"{}\" does not exist",
                            name.value, meta.name
                        ),
                    ));
                };
                attribute.type_oid = exec_oid;
            }
        }
        // Update catalog entry.
        let category = TypeCategory::from_code(meta.category).unwrap_or(TypeCategory::User);
        let mut updated_entry = TypeEntry::new(
            Oid::new(meta.oid),
            &meta.name,
            Oid::new(meta.namespace),
            meta.typlen,
            meta.typbyval,
            category,
        )
        .map_err(catalog_error)?
        .with_array(Oid::new(meta.array_oid));
        updated_entry.element_oid = Oid::new(meta.element_oid);
        self.catalog
            .replace_type(updated_entry)
            .map_err(catalog_error)?;
        self.update_type_row(&meta, snapshot, xid, command_id)?;
        if meta.kind == UserTypeKind::Enum {
            self.write_enum_rows(meta.oid, &meta.labels, xid, command_id)?;
        }
        if let Some(rel_oid) = (meta.relation_oid != 0).then_some(meta.relation_oid)
            && let Ok(mut relation) = self.catalog.relation_by_oid(Oid::new(rel_oid)).cloned()
        {
            let mut new_columns = Vec::new();
            for (index, attr) in meta.attributes.iter().enumerate() {
                let mut column = Attribute::new(
                    &attr.name,
                    Oid::new(attr.type_oid),
                    i16::try_from(index + 1).unwrap_or(i16::MAX),
                )
                .map_err(catalog_error)?;
                column.not_null = attr.not_null;
                new_columns.push(column);
            }
            relation.columns = new_columns;
            self.catalog
                .replace_relation(relation)
                .map_err(catalog_error)?;
        }
        if let Some((old_name, new_name)) = renamed_to {
            if let Some(array_meta) =
                self.ddl
                    .types
                    .get(&meta.array_oid)
                    .cloned()
                    .map(|mut array_meta| {
                        array_meta.name = format!("_{new_name}");
                        array_meta
                    })
            {
                self.ddl.types.insert(meta.array_oid, array_meta);
            }
            let _ = old_name;
        }
        self.ddl.types.insert(type_oid, meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER TYPE"))
    }

    // -----------------------------------------------------------------------
    // Functions and languages
    // -----------------------------------------------------------------------

    fn language_oid(&self, name: &str) -> Option<u32> {
        if let Some(meta) = self.ddl.languages.values().find(|meta| meta.name == name) {
            return Some(meta.oid);
        }
        match name {
            "internal" => Some(12),
            "c" => Some(13),
            "sql" => Some(14),
            "plpgsql" => Some(13_647),
            _ => None,
        }
    }

    fn function_oid_by_name(&self, name: &ObjectName) -> Option<u32> {
        let function_name = name.parts.last()?.value.as_str();
        self.catalog
            .functions()
            .find(|entry| entry.name == function_name)
            .map(|entry| entry.oid.value())
    }

    fn create_function(
        &mut self,
        create: &CreateFunctionStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let Some(language_ident) = &create.language else {
            return Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "no language specified",
            ));
        };
        let language = language_ident.value.clone();
        if self.language_oid(&language).is_none() {
            return Err(DbError::new(
                "42704",
                format!("language \"{language}\" does not exist"),
            ));
        }
        let mut arg_types = Vec::new();
        let mut arg_names = Vec::new();
        let mut arg_modes = Vec::new();
        let mut arg_defaults = Vec::new();
        let mut saw_default = false;
        for parameter in &create.args {
            let (_, exec_oid) = self.resolve_declared_type(&parameter.type_name.words)?;
            arg_names.push(
                parameter
                    .name
                    .as_ref()
                    .map(|name| name.value.clone())
                    .unwrap_or_default(),
            );
            arg_modes.push(match parameter.mode {
                FunctionParamMode::In => "i".to_owned(),
                FunctionParamMode::Out => "o".to_owned(),
                FunctionParamMode::InOut => "b".to_owned(),
                FunctionParamMode::Variadic => "v".to_owned(),
            });
            if parameter.mode != FunctionParamMode::Out {
                arg_types.push(Oid::new(exec_oid));
                let default = parameter
                    .default
                    .as_ref()
                    .map(rusty_sql::deparse_expr);
                if default.is_some() {
                    saw_default = true;
                } else if saw_default {
                    return Err(DbError::new(
                        "42P13",
                        "input parameters after one with a default value must also have defaults",
                    ));
                }
                arg_defaults.push(default);
            }
        }
        let mut returns_table = Vec::new();
        for column in &create.returns_table {
            let (_, exec_oid) = self.resolve_declared_type(&column.type_name.words)?;
            returns_table.push((column.name.value.clone(), exec_oid));
        }
        let returns_set = create.returns_set || !returns_table.is_empty();
        let return_type = if !returns_table.is_empty() {
            rusty_catalog::oid::OID_RECORD
        } else {
            match &create.returns {
                Some(returns) => {
                    let (_, exec_oid) = self.resolve_declared_type(&returns.words)?;
                    Oid::new(exec_oid)
                }
                None => Oid::new(oid::OID_VOID),
            }
        };
        let mut volatility = Volatility::Volatile;
        let mut strict = false;
        for option in &create.options {
            match option.name.as_str() {
                "IMMUTABLE" => volatility = Volatility::Immutable,
                "STABLE" => volatility = Volatility::Stable,
                "VOLATILE" => volatility = Volatility::Volatile,
                "STRICT" => strict = true,
                _ => {}
            }
        }
        let existing: Option<FunctionEntry> = self
            .catalog
            .functions()
            .find(|entry| {
                entry.name == name && entry.namespace == namespace && entry.arg_types == arg_types
            })
            .cloned();
        if existing.is_some() && !create.or_replace {
            return Err(DbError::new(
                "42723",
                format!("function \"{name}\" already exists with same argument types"),
            ));
        }
        let oid = match &existing {
            Some(existing) => existing.oid,
            None => self.catalog.allocate_oid().map_err(catalog_error)?,
        };
        let owner = self.owner_oid(user);
        let body = create.body.clone().unwrap_or_default();
        let mut entry = FunctionEntry::new(
            oid,
            &name,
            namespace,
            owner,
            arg_types,
            return_type,
            body.clone(),
        )
        .map_err(catalog_error)?;
        entry.kind = if create.is_procedure {
            FunctionKind::Procedure
        } else {
            FunctionKind::Normal
        };
        entry.volatility = volatility;
        entry.strict = strict;
        let meta = FunctionMeta {
            entry: entry.clone(),
            language,
            body: create.body.clone(),
            arg_names,
            arg_modes,
            is_procedure: create.is_procedure,
            returns_set,
            returns_table,
            arg_defaults,
        };
        if existing.is_some() {
            self.catalog
                .replace_function(entry.clone())
                .map_err(catalog_error)?;
            self.delete_system_row_by_oid(
                PG_PROC_RELATION,
                oid.value(),
                &self.snapshot(command_id),
                xid,
                command_id,
            )?;
        } else {
            self.catalog
                .add_function(entry.clone())
                .map_err(catalog_error)?;
        }
        self.insert_function_row(&meta, xid, command_id)?;
        self.ddl.functions.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command(if create.is_procedure {
            "CREATE PROCEDURE"
        } else {
            "CREATE FUNCTION"
        }))
    }

    #[allow(clippy::too_many_arguments)]
    /// Runs a user-defined PL/pgSQL scalar function and returns its value.
    ///
    /// The call is executed in the current transaction through
    /// [`EngineSpi`], so SQL statements inside the body see the same storage
    /// and snapshot progression as a `DO` block.
    #[allow(clippy::too_many_arguments)]
    fn invoke_plpgsql_function(
        &mut self,
        meta: &FunctionMeta,
        args: &[Datum],
        xid: TransactionId,
        command_counter: &mut u32,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
    ) -> Result<Datum, DbError> {
        let return_oid = meta.entry.return_type.value();
        let result = self.invoke_plpgsql_call(
            meta,
            args,
            xid,
            command_counter,
            batch_size,
            access_method,
            session_id,
            user,
            database,
        )?;
        if return_oid == oid::OID_VOID {
            Ok(Datum::Null)
        } else {
            Ok(result.value)
        }
    }

    /// Runs a user-defined PL/pgSQL function and returns its full result,
    /// including the rows emitted by `RETURN NEXT` and `RETURN QUERY`.
    #[allow(clippy::too_many_arguments)]
    fn invoke_plpgsql_call(
        &mut self,
        meta: &FunctionMeta,
        args: &[Datum],
        xid: TransactionId,
        command_counter: &mut u32,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
    ) -> Result<rusty_plpgsql::CallResult, DbError> {
        let body = meta.body.as_deref().unwrap_or(&meta.entry.source);
        let params: Vec<rusty_plpgsql::ParamDef> = meta
            .entry
            .arg_types
            .iter()
            .enumerate()
            .map(|(index, arg_oid)| {
                let name = meta
                    .arg_names
                    .get(index)
                    .filter(|name| !name.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("arg{}", index + 1));
                rusty_plpgsql::ParamDef::new(name, arg_oid.value())
            })
            .collect();
        let return_oid = meta.entry.return_type.value();
        let mut function = PlpgsqlFunction::compile_with_params(body, &params, return_oid)
            .map_err(plpgsql_to_db)?
            .with_max_depth(MAX_PLPGSQL_CALL_DEPTH)
            .with_name(meta.entry.name.clone())
            .with_routine_oid(meta.entry.oid.value());
        let mut resolver = EngineFunctionResolver {
            functions: self.ddl.functions.clone(),
        };
        let mut spi = EngineSpi {
            inner: self,
            xid,
            command_counter,
            batch_size: batch_size.max(1),
            access_method: access_method.to_owned(),
            session_id,
            user: user.to_owned(),
            database: database.to_owned(),
        };
        function
            .call_with_resolver(args, &mut spi, &mut resolver)
            .map_err(plpgsql_to_db)
    }

    fn call_procedure(
        &mut self,
        call: &rusty_sql::ast::CallStmt,
        xid: TransactionId,
        _command_id: CommandId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let name = call
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let meta = self
            .ddl
            .functions
            .values()
            .find(|meta| meta.entry.name == name && meta.is_procedure)
            .cloned();
        let Some(meta) = meta else {
            return Err(DbError::new(
                "42883",
                format!("procedure {name} does not exist"),
            ));
        };
        let body = meta.body.as_deref().unwrap_or(&meta.entry.source);
        let mut argument_state = SessionState::new(
            GucMap::with_defaults(),
            user.to_owned(),
            database.to_owned(),
            session_id,
            0,
        );
        argument_state.params = Vec::new();
        let args: Vec<Datum> = call
            .args
            .iter()
            .map(|argument| crate::exec::eval_expr(&argument_state, argument).map(|value| value.datum))
            .collect::<Result<_, _>>()?;
        if meta.language.eq_ignore_ascii_case("sql") {
            let statements = rusty_sql::parse_sql(body).map_err(|error| {
                DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    format!("{} at or near \"{}\"", error.message, error.near),
                )
            })?;
            for mut statement in statements {
                if matches!(statement, Statement::Empty(_)) {
                    continue;
                }
                if !args.is_empty() {
                    crate::user_functions::substitute_statement_parameters(
                        &mut statement,
                        &meta,
                        &call.args,
                    )?;
                }
                crate::user_functions::expand_statement(
                    &self.ddl.functions,
                    &self.catalog,
                    &mut statement,
                    None,
                )?;
                *command_counter = command_counter.saturating_add(1);
                let inner_command_id = CommandId::from_u32(*command_counter);
                let snapshot = self.snapshot(inner_command_id);
                self.run(
                    &statement,
                    &[],
                    &snapshot,
                    xid,
                    inner_command_id,
                    batch_size.max(1),
                    access_method,
                    session_id,
                    user,
                    database,
                    command_counter,
                )?;
            }
        } else if meta.language.eq_ignore_ascii_case("plpgsql") {
            let params: Vec<rusty_plpgsql::ParamDef> = meta
                .arg_names
                .iter()
                .zip(meta.entry.arg_types.iter())
                .map(|(n, oid)| rusty_plpgsql::ParamDef::new(n.clone(), oid.value()))
                .collect();
            let mut function = rusty_plpgsql::PlpgsqlFunction::compile_procedure(body, &params)
                .map_err(plpgsql_to_db)?;
            let mut spi = EngineSpi {
                inner: self,
                xid,
                command_counter,
                batch_size: batch_size.max(1),
                access_method: access_method.to_owned(),
                session_id,
                user: user.to_owned(),
                database: database.to_owned(),
            };
            function.call(&args, &mut spi).map_err(plpgsql_to_db)?;
        } else {
            return Err(DbError::feature_not_supported(&format!(
                "procedures in language \"{}\"",
                meta.language
            )));
        }
        Ok(QueryResult::command("CALL"))
    }

    fn insert_function_row(
        &mut self,
        meta: &FunctionMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let language_oid = self.language_oid(&meta.language).unwrap_or(0);
        let arg_types = meta
            .entry
            .arg_types
            .iter()
            .map(|oid| oid.value().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let arg_names = if meta.arg_names.iter().all(String::is_empty) {
            Datum::Null
        } else {
            Datum::Text(meta.arg_names.join(" "))
        };
        let arg_modes = if meta.arg_modes.is_empty() {
            Datum::Null
        } else {
            Datum::Text(meta.arg_modes.join(""))
        };
        let source = meta
            .body
            .clone()
            .unwrap_or_else(|| meta.entry.source.clone());
        self.insert_system_row(
            PG_PROC_RELATION,
            &[
                ("oid", Datum::Oid(meta.entry.oid.value())),
                ("proname", Datum::Text(meta.entry.name.clone())),
                ("pronamespace", Datum::Oid(meta.entry.namespace.value())),
                ("proowner", Datum::Oid(meta.entry.owner.value())),
                ("prorettype", Datum::Oid(meta.entry.return_type.value())),
                ("proargtypes", Datum::Text(arg_types)),
                ("prosrc", Datum::Text(source)),
                ("prokind", Datum::Text(meta.entry.kind.code().to_string())),
                (
                    "provolatile",
                    Datum::Text(meta.entry.volatility.code().to_string()),
                ),
                ("proisstrict", Datum::Bool(meta.entry.strict)),
                ("prolang", Datum::Oid(language_oid)),
                ("proargnames", arg_names),
                ("proargmodes", arg_modes),
            ],
            xid,
            command_id,
        )
    }

    fn create_language(
        &mut self,
        create: &CreateLanguageStmt,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let name = create.name.value.clone();
        let name_position = self.system_column(PG_LANGUAGE_RELATION, "lanname")?;
        let oid_position = self.system_column(PG_LANGUAGE_RELATION, "oid")?;
        let snapshot = self.snapshot(command_id);
        let existing = self
            .system_rows(PG_LANGUAGE_RELATION, &snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, name_position) == Some(&name));
        let handler = create
            .handler
            .as_ref()
            .and_then(|name| self.function_oid_by_name(name))
            .unwrap_or(0);
        let inline = create
            .inline
            .as_ref()
            .and_then(|name| self.function_oid_by_name(name))
            .unwrap_or(0);
        let validator = create
            .validator
            .as_ref()
            .and_then(|name| self.function_oid_by_name(name))
            .unwrap_or(0);
        if let Some(row) = existing {
            if !create.or_replace {
                return Err(DbError::new(
                    "42710",
                    format!("language \"{name}\" already exists"),
                ));
            }
            let oid = row_oid(&row, oid_position).unwrap_or(0);
            self.delete_system_row_by_oid(PG_LANGUAGE_RELATION, oid, &snapshot, xid, command_id)?;
            let meta = LanguageMeta {
                oid,
                name: name.clone(),
                trusted: create.trusted,
                handler,
                inline,
                validator,
            };
            self.insert_language_row(&meta, xid, command_id)?;
            if self.ddl.languages.contains_key(&oid) {
                self.ddl.languages.insert(oid, meta);
            }
            self.persist_ddl()?;
            return Ok(QueryResult::command("CREATE LANGUAGE"));
        }
        let oid_value = self.catalog.allocate_oid().map_err(catalog_error)?.value();
        let meta = LanguageMeta {
            oid: oid_value,
            name: name.clone(),
            trusted: create.trusted,
            handler,
            inline,
            validator,
        };
        self.insert_language_row(&meta, xid, command_id)?;
        self.ddl.languages.insert(oid_value, meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE LANGUAGE"))
    }

    fn insert_language_row(
        &mut self,
        meta: &LanguageMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        self.insert_system_row(
            PG_LANGUAGE_RELATION,
            &[
                ("oid", Datum::Oid(meta.oid)),
                ("lanname", Datum::Text(meta.name.clone())),
                ("lanispl", Datum::Bool(true)),
                ("lanpltrusted", Datum::Bool(meta.trusted)),
                ("lanplcallfoid", Datum::Oid(meta.handler)),
                ("laninline", Datum::Oid(meta.inline)),
                ("lanvalidator", Datum::Oid(meta.validator)),
            ],
            xid,
            command_id,
        )
    }

    // -----------------------------------------------------------------------
    // Tablespaces, databases and roles
    // -----------------------------------------------------------------------

    fn create_tablespace(
        &mut self,
        create: &CreateTablespaceStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let name = create.name.value.clone();
        if matches!(name.as_str(), "pg_default" | "pg_global") {
            return Err(DbError::new(
                "42710",
                format!("tablespace \"{name}\" already exists"),
            ));
        }
        let name_position = self.system_column(PG_TABLESPACE_RELATION, "spcname")?;
        let snapshot = self.snapshot(command_id);
        let existing = self
            .system_rows(PG_TABLESPACE_RELATION, &snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, name_position) == Some(&name));
        if existing.is_some() {
            return Err(DbError::new(
                "42710",
                format!("tablespace \"{name}\" already exists"),
            ));
        }
        let Some(location) = &create.location else {
            return Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "CREATE TABLESPACE requires LOCATION",
            ));
        };
        let owner = match &create.owner {
            Some(owner) => self.require_role_oid(&owner.value)?,
            None => self.owner_oid(user),
        };
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let options: Vec<String> = create
            .options
            .iter()
            .map(|option| format!("{}={}", option.name.value, expr_option_text(&option.value)))
            .collect();
        let meta = TablespaceMeta {
            oid: oid.value(),
            name: name.clone(),
            owner: owner.value(),
            location: Some(location.clone()),
            options: options.clone(),
        };
        self.insert_tablespace_row(&meta, xid, command_id)?;
        self.ddl.tablespaces.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE TABLESPACE"))
    }

    fn insert_tablespace_row(
        &mut self,
        meta: &TablespaceMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let options = if meta.options.is_empty() {
            Datum::Null
        } else {
            Datum::Text(meta.options.join(", "))
        };
        self.insert_system_row(
            PG_TABLESPACE_RELATION,
            &[
                ("oid", Datum::Oid(meta.oid)),
                ("spcname", Datum::Text(meta.name.clone())),
                ("spcowner", Datum::Oid(meta.owner)),
                ("spcoptions", options),
            ],
            xid,
            command_id,
        )
    }

    fn alter_tablespace(
        &mut self,
        alter: &AlterTablespaceStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let name = alter.name.value.clone();
        if matches!(name.as_str(), "pg_default" | "pg_global")
            && matches!(alter.action, AlterTablespaceAction::RenameTo(_))
        {
            return Err(DbError::new(
                "0A000",
                format!("cannot rename tablespace \"{name}\""),
            ));
        }
        let name_position = self.system_column(PG_TABLESPACE_RELATION, "spcname")?;
        let oid_position = self.system_column(PG_TABLESPACE_RELATION, "oid")?;
        let owner_position = self.system_column(PG_TABLESPACE_RELATION, "spcowner")?;
        let existing = self
            .system_rows(PG_TABLESPACE_RELATION, snapshot, xid)?
            .into_iter()
            .find(|row| row_text(row, name_position) == Some(&name));
        let Some(row) = existing else {
            return Err(DbError::new(
                "42704",
                format!("tablespace \"{name}\" does not exist"),
            ));
        };
        let ts_oid = row_oid(&row, oid_position).unwrap_or(0);
        let mut meta = self.ddl.tablespaces.get(&ts_oid).cloned().unwrap_or(TablespaceMeta {
            oid: ts_oid,
            name: name.clone(),
            owner: row_oid(&row, owner_position).unwrap_or(0),
            location: None,
            options: Vec::new(),
        });
        match &alter.action {
            AlterTablespaceAction::RenameTo(new_name) => {
                let new_name = new_name.value.clone();
                if matches!(new_name.as_str(), "pg_default" | "pg_global") {
                    return Err(DbError::new(
                        "42939",
                        format!("reserved tablespace name \"{new_name}\""),
                    ));
                }
                let exists = self
                    .system_rows(PG_TABLESPACE_RELATION, snapshot, xid)?
                    .into_iter()
                    .any(|r| row_text(&r, name_position) == Some(&new_name));
                if exists {
                    return Err(DbError::new(
                        "42710",
                        format!("tablespace \"{new_name}\" already exists"),
                    ));
                }
                self.delete_system_rows(
                    PG_TABLESPACE_RELATION,
                    |candidate| candidate.get(oid_position) == Some(&Datum::Oid(ts_oid)),
                    snapshot,
                    xid,
                    command_id,
                )?;
                meta.name = new_name;
                self.insert_tablespace_row(&meta, xid, command_id)?;
            }
            AlterTablespaceAction::OwnerTo(owner) => {
                let owner_oid = self.require_role_oid(&owner.value)?;
                self.delete_system_rows(
                    PG_TABLESPACE_RELATION,
                    |candidate| candidate.get(oid_position) == Some(&Datum::Oid(ts_oid)),
                    snapshot,
                    xid,
                    command_id,
                )?;
                meta.owner = owner_oid.value();
                self.insert_tablespace_row(&meta, xid, command_id)?;
            }
            AlterTablespaceAction::SetOptions(options) => {
                for option in options {
                    let entry = format!(
                        "{}={}",
                        option.name.value,
                        expr_option_text(&option.value)
                    );
                    let prefix = format!("{}=", option.name.value);
                    if let Some(pos) = meta.options.iter().position(|o| o.starts_with(&prefix)) {
                        meta.options[pos] = entry;
                    } else {
                        meta.options.push(entry);
                    }
                }
                self.delete_system_rows(
                    PG_TABLESPACE_RELATION,
                    |candidate| candidate.get(oid_position) == Some(&Datum::Oid(ts_oid)),
                    snapshot,
                    xid,
                    command_id,
                )?;
                self.insert_tablespace_row(&meta, xid, command_id)?;
            }
            AlterTablespaceAction::ResetOptions(options) => {
                meta.options.retain(|o| {
                    !options
                        .iter()
                        .any(|opt| o.starts_with(&format!("{}=", opt.value)))
                });
                self.delete_system_rows(
                    PG_TABLESPACE_RELATION,
                    |candidate| candidate.get(oid_position) == Some(&Datum::Oid(ts_oid)),
                    snapshot,
                    xid,
                    command_id,
                )?;
                self.insert_tablespace_row(&meta, xid, command_id)?;
            }
        }
        self.ddl.tablespaces.insert(ts_oid, meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER TABLESPACE"))
    }

    fn create_database(
        &mut self,
        create: &CreateDatabaseStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let name = create.name.value.clone();
        if self.catalog.database(&name).is_ok() {
            return Err(DbError::new(
                "42P04",
                format!("database \"{name}\" already exists"),
            ));
        }
        let mut template = "template1".to_owned();
        let mut encoding_option: Option<String> = None;
        let mut collate: Option<String> = None;
        let mut ctype: Option<String> = None;
        let mut locale: Option<String> = None;
        let mut owner_option: Option<String> = None;
        let mut connection_limit: i32 = -1;
        let mut is_template = false;
        let mut allow_connections = true;
        for option in &create.options {
            let option_name = option.name.value.to_ascii_lowercase();
            let value = expr_option_text(&option.value);
            match option_name.as_str() {
                "template" => template = value,
                "encoding" => encoding_option = Some(value),
                "lc_collate" => collate = Some(value),
                "lc_ctype" => ctype = Some(value),
                "locale" => locale = Some(value),
                "owner" => owner_option = Some(value),
                "connection limit" | "connection_limit" => {
                    connection_limit = value.parse::<i32>().map_err(|_| {
                        DbError::new(
                            "22023",
                            format!(
                                "invalid value for parameter \"connection limit\": \"{value}\""
                            ),
                        )
                    })?;
                }
                "is_template" => {
                    is_template = option_value_bool(&value)?;
                }
                "allow_connections" => {
                    allow_connections = option_value_bool(&value)?;
                }
                "tablespace" | "oid" | "strategy" => {}
                other => {
                    return Err(DbError::new(
                        "42601",
                        format!("unrecognized CREATE DATABASE option \"{other}\""),
                    ));
                }
            }
        }
        let template_entry = self.catalog.database(&template).map_err(|_| {
            DbError::new(
                sqlstate::INVALID_CATALOG_NAME,
                format!("database \"{template}\" does not exist"),
            )
        })?;
        let template_encoding = template_entry.encoding;
        let template_oid = template_entry.oid;
        let encoding = match encoding_option {
            Some(value) => parse_encoding(&value)?,
            None => template_encoding,
        };
        let collate = locale.clone().or(collate).unwrap_or_else(|| "C".to_owned());
        let ctype = locale.or(ctype).unwrap_or_else(|| "C".to_owned());
        let owner = match owner_option {
            Some(owner) => self.require_role_oid(&owner)?,
            None => self.owner_oid(user),
        };
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut entry = DatabaseEntry::new(oid, &name, owner).map_err(catalog_error)?;
        entry.encoding = encoding;
        entry.allow_connections = allow_connections;
        entry.is_template = is_template;
        self.catalog.add_database(entry).map_err(catalog_error)?;
        let meta = DatabaseMeta {
            oid: oid.value(),
            name: name.clone(),
            owner: owner.value(),
            encoding,
            allow_connections,
            is_template,
            collate,
            ctype,
            connection_limit,
            settings: BTreeMap::new(),
        };
        self.insert_database_row(&meta, xid, command_id)?;
        let _ = template_oid;
        self.ddl.databases.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE DATABASE"))
    }

    fn alter_database(
        &mut self,
        alter: &AlterDatabaseStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        current_database: &str,
    ) -> Result<QueryResult, DbError> {
        let database = self
            .catalog
            .database(&alter.name.value)
            .map_err(|_| {
                DbError::new(
                    sqlstate::INVALID_CATALOG_NAME,
                    format!("database \"{}\" does not exist", alter.name.value),
                )
            })?
            .clone();
        let mut meta = self
            .ddl
            .databases
            .get(&database.oid.value())
            .cloned()
            .unwrap_or_else(|| DatabaseMeta {
                oid: database.oid.value(),
                name: database.name.clone(),
                owner: database.owner.value(),
                encoding: database.encoding,
                allow_connections: database.allow_connections,
                is_template: database.is_template,
                collate: "C".to_owned(),
                ctype: "C".to_owned(),
                connection_limit: -1,
                settings: BTreeMap::new(),
            });
        match &alter.action {
            AlterDatabaseAction::RenameTo(new) => {
                if database.name == current_database {
                    return Err(DbError::new("55006", "current database cannot be renamed"));
                }
                if self.catalog.database(&new.value).is_ok() {
                    return Err(DbError::new(
                        "42P04",
                        format!("database \"{}\" already exists", new.value),
                    ));
                }
                meta.name = new.value.clone();
            }
            AlterDatabaseAction::OwnerTo(role) => {
                meta.owner = self.require_role_oid(&role.value)?.value();
            }
            AlterDatabaseAction::SetTablespace(_) => {
                return Err(DbError::feature_not_supported(
                    "ALTER DATABASE SET TABLESPACE",
                ));
            }
            AlterDatabaseAction::Options(options) => {
                for option in options {
                    let option_name = option.name.to_ascii_lowercase();
                    let value = option.value.clone().unwrap_or_default();
                    match option_name.as_str() {
                        "allow_connections" => {
                            meta.allow_connections = option_value_bool(&value)?;
                        }
                        "is_template" => {
                            meta.is_template = option_value_bool(&value)?;
                        }
                        "connection limit" | "connection_limit" => {
                            meta.connection_limit = value.parse::<i32>().map_err(|_| {
                                DbError::new(
                                    "22023",
                                    format!(
                                        "invalid value for parameter \"connection limit\": \"{value}\""
                                    ),
                                )
                            })?;
                        }
                        _ => {}
                    }
                }
            }
            AlterDatabaseAction::Set { name, value } => {
                apply_setting_action(&mut meta.settings, name, value)?;
            }
            AlterDatabaseAction::Reset(name) => {
                let parameter = setting_parameter_name(name)?;
                meta.settings.remove(&parameter);
            }
            AlterDatabaseAction::RefreshCollation => {}
        }
        let mut updated = database.clone();
        updated.name = meta.name.clone();
        updated.owner = Oid::new(meta.owner);
        updated.allow_connections = meta.allow_connections;
        updated.is_template = meta.is_template;
        updated.encoding = meta.encoding;
        self.catalog
            .replace_database(updated)
            .map_err(catalog_error)?;
        self.delete_system_row_by_oid(
            PG_DATABASE_RELATION,
            database.oid.value(),
            snapshot,
            xid,
            command_id,
        )?;
        self.insert_database_row(&meta, xid, command_id)?;
        self.ddl.databases.insert(meta.oid, meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER DATABASE"))
    }

    fn insert_database_row(
        &mut self,
        meta: &DatabaseMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let encoding = i32::try_from(meta.encoding).unwrap_or(ENCODING_UTF8 as i32);
        self.insert_system_row(
            PG_DATABASE_RELATION,
            &[
                ("oid", Datum::Oid(meta.oid)),
                ("datname", Datum::Text(meta.name.clone())),
                ("datdba", Datum::Oid(meta.owner)),
                ("encoding", Datum::Int4(encoding)),
                ("datallowconn", Datum::Bool(meta.allow_connections)),
                ("datistemplate", Datum::Bool(meta.is_template)),
                ("datcollate", Datum::Text(meta.collate.clone())),
                ("datctype", Datum::Text(meta.ctype.clone())),
                ("datconnlimit", Datum::Int4(meta.connection_limit)),
            ],
            xid,
            command_id,
        )
    }

    fn create_role(
        &mut self,
        create: &CreateRoleStmt,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let name = create.name.value.clone();
        if self.catalog.role(&name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE ROLE"));
            }
            return Err(DbError::new(
                "42710",
                format!("role \"{name}\" already exists"),
            ));
        }
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut entry = RoleEntry::new(oid, &name).map_err(catalog_error)?;
        let mut valid_until = None;
        self.apply_role_options(&mut entry, &create.options, &mut valid_until)?;
        self.catalog
            .add_role(entry.clone())
            .map_err(catalog_error)?;
        let meta = RoleMeta {
            entry: entry.clone(),
            valid_until,
            settings: BTreeMap::new(),
        };
        self.insert_role_row(&meta, xid, command_id)?;
        self.ddl.roles.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE ROLE"))
    }

    /// Executes `GRANT`/`REVOKE` for table and sequence privileges.
    ///
    /// Role-membership grants and other object kinds are not supported.
    /// `CASCADE`/`RESTRICT` on revoke do not affect dependent grants made by
    /// grantees through a grant option; only the named grantee's own items
    /// are changed. Revoking a privilege the grantee does not hold succeeds
    /// silently, as in PostgreSQL.
    fn grant_revoke(
        &mut self,
        grant: &GrantStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        if grant.admin_option || grant.inherit_option.is_some() || grant.set_option.is_some() {
            return Err(DbError::feature_not_supported("GRANT/REVOKE options"));
        }
        let (privilege_specs, object_names, is_sequence) = match &grant.target {
            GrantTarget::Privileges {
                privileges,
                objects,
            } => match objects {
                GrantObjects::Tables(names) => (privileges, names, false),
                GrantObjects::Sequences(names) => (privileges, names, true),
                _ => {
                    return Err(DbError::feature_not_supported(
                        "GRANT/REVOKE object kind",
                    ));
                }
            },
            GrantTarget::Roles(roles) => {
                return self.grant_revoke_roles(
                    grant,
                    roles,
                    snapshot,
                    xid,
                    command_id,
                    user,
                );
            }
        };

        // Resolve grantees and the grantor before mutating anything.
        let grantor = self
            .catalog
            .role(user)
            .map(|role| role.oid)
            .unwrap_or(BOOTSTRAP_SUPERUSER);
        let mut grantees: Vec<Oid> = Vec::with_capacity(grant.grantees.len());
        for spec in &grant.grantees {
            let oid = match spec {
                RoleSpec::Public => ACL_PUBLIC,
                RoleSpec::CurrentUser | RoleSpec::SessionUser => {
                    self.catalog.role(user).map(|role| role.oid).unwrap_or(grantor)
                }
                RoleSpec::Name(name) => {
                    if name.value.is_empty() {
                        return Err(DbError::new(
                            sqlstate::UNDEFINED_OBJECT,
                            "role \"\" does not exist",
                        ));
                    }
                    self.catalog.role(&name.value).map(|role| role.oid).map_err(|_| {
                        DbError::new(
                            sqlstate::UNDEFINED_OBJECT,
                            format!("role \"{}\" does not exist", name.value),
                        )
                    })?
                }
            };
            if !grantees.contains(&oid) {
                grantees.push(oid);
            }
        }
        if grantees.is_empty() {
            return Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "GRANT/REVOKE requires a grantee",
            ));
        }

        // Resolve relations and column targets before mutating anything.
        #[allow(clippy::type_complexity)]
        let mut plans: Vec<(
            Relation,
            Vec<(CatalogPrivileges, Vec<i16>)>,
        )> = Vec::with_capacity(object_names.len());
        for name in object_names {
            let relation = self.resolve_relation(name)?.clone();
            let mut entries: Vec<(CatalogPrivileges, Vec<i16>)> = Vec::new();
            if privilege_specs.is_empty() {
                entries.push((all_catalog_privileges(is_sequence), Vec::new()));
            }
            for spec in privilege_specs {
                let privileges = catalog_privileges(&spec.name, is_sequence)?;
                if !spec.columns.is_empty()
                    && !matches!(
                        spec.name.as_str(),
                        "SELECT" | "INSERT" | "UPDATE" | "REFERENCES"
                    )
                {
                    return Err(DbError::new(
                        sqlstate::SYNTAX_ERROR,
                        format!("invalid privilege type {} for column privileges", spec.name),
                    ));
                }
                let mut attnums = Vec::with_capacity(spec.columns.len());
                for column in &spec.columns {
                    let attribute = relation.attribute(&column.value).map_err(|_| {
                        DbError::new(
                            "42703",
                            format!(
                                "column \"{}\" of relation \"{}\" does not exist",
                                column.value, relation.name
                            ),
                        )
                    })?;
                    attnums.push(attribute.attnum);
                }
                entries.push((privileges, attnums));
            }
            plans.push((relation, entries));
        }

        let mut touched_columns: Vec<(Oid, Attribute)> = Vec::new();
        for (relation, entries) in &mut plans {
            let mut updated = relation.clone();
            for grantee in &grantees {
                for (privileges, attnums) in &mut *entries {
                    if attnums.is_empty() {
                        self.apply_acl(
                            &mut updated.acl,
                            *grantee,
                            grantor,
                            *privileges,
                            grant,
                        );
                    } else {
                        for attnum in attnums {
                            let attribute = updated
                                .columns
                                .iter_mut()
                                .find(|candidate| candidate.attnum == *attnum)
                                .ok_or_else(|| {
                                    DbError::new("42703", "column does not exist")
                                })?;
                            self.apply_acl(
                                &mut attribute.acl,
                                *grantee,
                                grantor,
                                *privileges,
                                grant,
                            );
                        }
                    }
                }
            }
            for attribute in &updated.columns {
                if relation
                    .columns
                    .iter()
                    .find(|candidate| candidate.attnum == attribute.attnum)
                    .is_none_or(|candidate| candidate.acl != attribute.acl)
                {
                    touched_columns.push((updated.oid, attribute.clone()));
                }
            }
            let oid = updated.oid;
            self.catalog
                .replace_relation(updated.clone())
                .map_err(catalog_error)?;
            if updated.acl.is_empty() {
                self.ddl.acls.remove(&oid.value());
            } else {
                self.ddl.acls.insert(oid.value(), updated.acl.to_text());
            }
            for attribute in &updated.columns {
                let key = (oid.value(), attribute.attnum);
                if attribute.acl.is_empty() {
                    self.ddl.column_acls.remove(&key);
                } else {
                    self.ddl
                        .column_acls
                        .insert(key, attribute.acl.to_text());
                }
            }
            *relation = updated;
            self.update_class_row(oid, snapshot, xid, command_id)?;
        }
        for (oid, attribute) in &touched_columns {
            self.update_attribute_row(*oid, attribute, snapshot, xid, command_id)?;
        }
        self.persist_ddl()?;
        Ok(QueryResult::command(if grant.revoke {
            "REVOKE"
        } else {
            "GRANT"
        }))
    }

    /// Executes `GRANT`/`REVOKE` role membership.
    fn grant_revoke_roles(
        &mut self,
        grant: &GrantStmt,
        roles: &[RoleSpec],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        if roles
            .iter()
            .chain(grant.grantees.iter())
            .any(|spec| matches!(spec, RoleSpec::Public))
        {
            return Err(DbError::feature_not_supported(
                "GRANT/REVOKE role membership",
            ));
        }
        let grantor = self
            .catalog
            .role(user)
            .map(|role| role.oid)
            .unwrap_or(BOOTSTRAP_SUPERUSER);
        let mut target_roles = Vec::new();
        for spec in roles {
            let oid = self.resolve_role_spec(spec, user, grantor)?;
            if !target_roles.contains(&oid) {
                target_roles.push(oid);
            }
        }
        let mut members = Vec::new();
        for spec in &grant.grantees {
            let oid = self.resolve_role_spec(spec, user, grantor)?;
            if !members.contains(&oid) {
                members.push(oid);
            }
        }
        if target_roles.is_empty() || members.is_empty() {
            return Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "GRANT/REVOKE requires a role and grantee",
            ));
        }
        for role in &target_roles {
            for member in &members {
                if grant.revoke {
                    let removed = self
                        .catalog
                        .revoke_role(*role, *member)
                        .map_err(catalog_error)?;
                    if let Some(entry) = removed {
                        self.delete_system_row_by_oid(
                            rusty_catalog::PG_AUTH_MEMBERS_RELATION,
                            entry.oid.value(),
                            snapshot,
                            xid,
                            command_id,
                        )?;
                        self.ddl.auth_members.remove(&entry.oid.value());
                    }
                } else {
                    let existing = self.catalog.auth_member(*role, *member).copied();
                    let entry = self
                        .catalog
                        .grant_role(*role, *member)
                        .map_err(catalog_error)?;
                    if let Some(entry) = entry {
                        if existing.is_some() {
                            self.delete_system_row_by_oid(
                                rusty_catalog::PG_AUTH_MEMBERS_RELATION,
                                entry.oid.value(),
                                snapshot,
                                xid,
                                command_id,
                            )?;
                        }
                        self.insert_system_row(
                            rusty_catalog::PG_AUTH_MEMBERS_RELATION,
                            &[
                                ("oid", Datum::Oid(entry.oid.value())),
                                ("roleid", Datum::Oid(entry.role.value())),
                                ("member", Datum::Oid(entry.member.value())),
                                ("grantor", Datum::Oid(entry.grantor.value())),
                                ("admin_option", Datum::Bool(entry.admin_option)),
                                ("inherit_option", Datum::Bool(entry.inherit_option)),
                                ("set_option", Datum::Bool(entry.set_option)),
                            ],
                            xid,
                            command_id,
                        )?;
                        self.ddl.auth_members.insert(entry.oid.value(), entry);
                    }
                }
            }
        }
        self.persist_ddl()?;
        Ok(QueryResult::command(if grant.revoke {
            "REVOKE"
        } else {
            "GRANT"
        }))
    }

    fn resolve_role_spec(
        &self,
        spec: &RoleSpec,
        user: &str,
        fallback: Oid,
    ) -> Result<Oid, DbError> {
        match spec {
            RoleSpec::Public => {
                Err(DbError::feature_not_supported(
                    "GRANT/REVOKE role membership",
                ))
            }
            RoleSpec::CurrentUser | RoleSpec::SessionUser => {
                Ok(self.catalog.role(user).map(|role| role.oid).unwrap_or(fallback))
            }
            RoleSpec::Name(name) => {
                if name.value.is_empty() {
                    return Err(DbError::new(
                        sqlstate::UNDEFINED_OBJECT,
                        "role \"\" does not exist",
                    ));
                }
                self.catalog
                    .role(&name.value)
                    .map(|role| role.oid)
                    .map_err(|_| {
                        DbError::new(
                            sqlstate::UNDEFINED_OBJECT,
                            format!("role \"{}\" does not exist", name.value),
                        )
                    })
            }
        }
    }

    fn apply_acl(
        &self,
        acl: &mut Acl,
        grantee: Oid,
        grantor: Oid,
        privileges: CatalogPrivileges,
        grant: &GrantStmt,
    ) {
        if grant.revoke {
            if grant.grant_option {
                acl.revoke_grant_option(grantee, privileges);
            } else {
                acl.revoke(grantee, privileges);
            }
        } else if grant.grant_option {
            acl.grant_with_option(grantor, grantee, privileges, privileges);
        } else {
            acl.grant(grantor, grantee, privileges);
        }
    }

    fn alter_role(
        &mut self,
        alter: &AlterRoleStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let role = self
            .catalog
            .role(&alter.name.value)
            .map_err(|_| {
                DbError::new(
                    "42704",
                    format!("role \"{}\" does not exist", alter.name.value),
                )
            })?
            .clone();
        let mut meta = self
            .ddl
            .roles
            .get(&role.oid.value())
            .cloned()
            .unwrap_or(RoleMeta {
                entry: role.clone(),
                valid_until: None,
                settings: BTreeMap::new(),
            });
        match &alter.action {
            AlterRoleAction::Options(options) => {
                self.apply_role_options(&mut meta.entry, options, &mut meta.valid_until)?;
            }
            AlterRoleAction::RenameTo(new) => {
                if self.catalog.role(&new.value).is_ok() {
                    return Err(DbError::new(
                        "42710",
                        format!("role \"{}\" already exists", new.value),
                    ));
                }
                meta.entry.name = new.value.clone();
            }
            AlterRoleAction::Set { name, value } => {
                apply_setting_action(&mut meta.settings, name, value)?;
            }
            AlterRoleAction::Reset(name) => {
                let parameter = setting_parameter_name(name)?;
                meta.settings.remove(&parameter);
            }
        }
        self.catalog
            .replace_role(meta.entry.clone())
            .map_err(catalog_error)?;
        self.delete_system_row_by_oid(
            PG_AUTHID_RELATION,
            role.oid.value(),
            snapshot,
            xid,
            command_id,
        )?;
        self.insert_role_row(&meta, xid, command_id)?;
        self.ddl.roles.insert(role.oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER ROLE"))
    }

    fn drop_owned(&self, text: &str) -> Result<QueryResult, DbError> {
        let roles = parse_owned_role_list(text)?;
        for role in &roles {
            self.resolve_role_name(role)?;
        }
        // Ownership tracking is not implemented; validated no-op.
        Ok(QueryResult::command("DROP OWNED"))
    }

    fn reassign_owned(&self, text: &str) -> Result<QueryResult, DbError> {
        let (old_roles, new_role) = parse_reassign_owned_roles(text)?;
        for role in &old_roles {
            self.resolve_role_name(role)?;
        }
        self.resolve_role_name(&new_role)?;
        // Ownership tracking is not implemented; validated no-op.
        Ok(QueryResult::command("REASSIGN OWNED"))
    }

    fn resolve_role_name(&self, name: &str) -> Result<(), DbError> {
        self.catalog.role(name).map(|_| ()).map_err(|_| {
            DbError::new("42704", format!("role \"{name}\" does not exist"))
        })
    }

    fn apply_role_options(
        &self,
        entry: &mut RoleEntry,
        options: &[RoleOption],
        valid_until: &mut Option<String>,
    ) -> Result<(), DbError> {
        for option in options {
            match option.name.as_str() {
                "SUPERUSER" => entry.superuser = true,
                "NOSUPERUSER" => entry.superuser = false,
                "INHERIT" => entry.inherit = true,
                "NOINHERIT" => entry.inherit = false,
                "CREATEROLE" => entry.create_role = true,
                "NOCREATEROLE" => entry.create_role = false,
                "CREATEDB" => entry.create_db = true,
                "NOCREATEDB" => entry.create_db = false,
                "LOGIN" => entry.login = true,
                "NOLOGIN" => entry.login = false,
                "REPLICATION" => entry.replication = true,
                "NOREPLICATION" => entry.replication = false,
                "BYPASSRLS" => entry.bypass_rls = true,
                "NOBYPASSRLS" => entry.bypass_rls = false,
                "CONNECTION LIMIT" => {
                    let value = option.value.as_deref().unwrap_or("-1");
                    entry.connection_limit = value.parse::<i32>().map_err(|_| {
                        DbError::new(
                            "22023",
                            format!(
                                "invalid value for parameter \"connection limit\": \"{value}\""
                            ),
                        )
                    })?;
                }
                "PASSWORD" => {
                    if let Some(value) = &option.value {
                        if value.eq_ignore_ascii_case("NULL") {
                            entry.password = None;
                        } else {
                            entry.password = Some(value.clone());
                        }
                    }
                }
                "VALID UNTIL" => {
                    *valid_until = option.value.clone();
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn insert_role_row(
        &mut self,
        meta: &RoleMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        self.insert_system_row(
            PG_AUTHID_RELATION,
            &[
                ("oid", Datum::Oid(meta.entry.oid.value())),
                ("rolname", Datum::Text(meta.entry.name.clone())),
                ("rolsuper", Datum::Bool(meta.entry.superuser)),
                ("rolinherit", Datum::Bool(meta.entry.inherit)),
                ("rolcreaterole", Datum::Bool(meta.entry.create_role)),
                ("rolcreatedb", Datum::Bool(meta.entry.create_db)),
                ("rolcanlogin", Datum::Bool(meta.entry.login)),
                ("rolreplication", Datum::Bool(meta.entry.replication)),
                ("rolbypassrls", Datum::Bool(meta.entry.bypass_rls)),
                ("rolconnlimit", Datum::Int4(meta.entry.connection_limit)),
                (
                    "rolpassword",
                    meta.entry
                        .password
                        .as_ref()
                        .map_or(Datum::Null, |password| Datum::Text(password.clone())),
                ),
                (
                    "rolvaliduntil",
                    meta.valid_until
                        .as_ref()
                        .map_or(Datum::Null, |value| Datum::Text(value.clone())),
                ),
            ],
            xid,
            command_id,
        )
    }

    // -----------------------------------------------------------------------
    // Triggers and policies
    // -----------------------------------------------------------------------

    fn create_trigger(
        &mut self,
        create: &CreateTriggerStmt,
        xid: TransactionId,
        command_id: CommandId,
        _user: &str,
    ) -> Result<QueryResult, DbError> {
        let relation = match self.resolve_relation(&create.table) {
            Ok(relation) => relation.clone(),
            Err(_) => {
                let table_name = create
                    .table
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                return Err(DbError::new(
                    "42704",
                    format!("table \"{table_name}\" does not exist"),
                ));
            }
        };
        if !matches!(
            relation.relkind,
            RelKind::Table | RelKind::PartitionedTable | RelKind::View
        ) {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a table or view", relation.name),
            ));
        }
        let function_oid = match self.function_oid_by_name(&create.function) {
            Some(oid) => oid,
            None => {
                let function_name = create
                    .function
                    .parts
                    .last()
                    .map(|part| part.value.clone())
                    .unwrap_or_default();
                match crate::builtin_triggers::oid_for_name(&function_name) {
                    Some(oid) => oid,
                    None => {
                        return Err(DbError::new(
                            "42704",
                            format!("function {function_name}() does not exist"),
                        ));
                    }
                }
            }
        };
        if self.ddl.triggers.values().any(|trigger| {
            trigger.name == create.name.value && trigger.relation == relation.oid.value()
        }) {
            return Err(DbError::new(
                "42710",
                format!(
                    "trigger \"{}\" for relation \"{}\" already exists",
                    create.name.value, relation.name
                ),
            ));
        }
        let timing = match create.timing {
            rusty_sql::ast::TriggerTiming::Before => "BEFORE",
            rusty_sql::ast::TriggerTiming::After => "AFTER",
            rusty_sql::ast::TriggerTiming::InsteadOf => "INSTEAD OF",
        };
        let mut events = Vec::new();
        for event in &create.events {
            match &event.kind {
                rusty_sql::ast::TriggerEventKind::Insert => {
                    events.push("INSERT");
                }
                rusty_sql::ast::TriggerEventKind::Delete => {
                    events.push("DELETE");
                }
                rusty_sql::ast::TriggerEventKind::Update(_) => {
                    events.push("UPDATE");
                }
                rusty_sql::ast::TriggerEventKind::Truncate => {
                    events.push("TRUNCATE");
                }
            }
        }
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let meta = TriggerMeta {
            oid: oid.value(),
            name: create.name.value.clone(),
            relation: relation.oid.value(),
            function_oid,
            timing: timing.to_owned(),
            events: events.join(" OR "),
            for_each_row: create.for_each_row,
            when: create.when.as_ref().map(rusty_sql::deparse_expr),
            args: create.args.clone(),
            enabled: true,
        };
        self.insert_trigger_row(&meta, xid, command_id)?;
        self.ddl.triggers.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE TRIGGER"))
    }

    fn insert_trigger_row(
        &mut self,
        meta: &TriggerMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let args = if meta.args.is_empty() {
            Datum::Null
        } else {
            Datum::Bytea(meta.args.join("\0").into_bytes())
        };
        let tgtype = trigger_tgtype(meta);
        self.insert_system_row(
            PG_TRIGGER_RELATION,
            &[
                ("oid", Datum::Oid(meta.oid)),
                ("tgrelid", Datum::Oid(meta.relation)),
                ("tgname", Datum::Text(meta.name.clone())),
                ("tgfoid", Datum::Oid(meta.function_oid)),
                (
                    "tgtype",
                    Datum::Int2(i16::try_from(tgtype).unwrap_or(i16::MAX)),
                ),
                (
                    "tgenabled",
                    Datum::Text(if meta.enabled { "O" } else { "D" }.to_owned()),
                ),
                ("tgisinternal", Datum::Bool(false)),
                ("tgconstraint", Datum::Oid(0)),
                ("tgdeferrable", Datum::Bool(false)),
                ("tginitdeferred", Datum::Bool(false)),
                ("tgargs", args),
            ],
            xid,
            command_id,
        )
    }

    fn create_policy(
        &mut self,
        create: &CreatePolicyStmt,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let relation = self.resolve_relation(&create.table)?.clone();
        if self.ddl.policies.values().any(|policy| {
            policy.name == create.name.value && policy.relation == relation.oid.value()
        }) {
            return Err(DbError::new(
                "42710",
                format!(
                    "policy \"{}\" for table \"{}\" already exists",
                    create.name.value, relation.name
                ),
            ));
        }
        let command = match create.command.unwrap_or(PolicyCommand::All) {
            PolicyCommand::All => "ALL",
            PolicyCommand::Select => "SELECT",
            PolicyCommand::Insert => "INSERT",
            PolicyCommand::Update => "UPDATE",
            PolicyCommand::Delete => "DELETE",
        };
        let roles: Vec<String> = create.roles.iter().map(|role| role.value.clone()).collect();
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let meta = PolicyMeta {
            oid: oid.value(),
            name: create.name.value.clone(),
            relation: relation.oid.value(),
            command: command.to_owned(),
            permissive: create.permissive.unwrap_or(true),
            roles,
            qual: create.using.as_ref().map(rusty_sql::deparse_expr),
            with_check: create.with_check.as_ref().map(rusty_sql::deparse_expr),
        };
        self.insert_policy_row(&meta, xid, command_id)?;
        self.ddl.policies.insert(oid.value(), meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE POLICY"))
    }

    fn alter_policy(
        &mut self,
        alter: &AlterPolicyStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let relation = self.resolve_relation(&alter.table)?.clone();
        let policy = self
            .ddl
            .policies
            .values()
            .find(|policy| {
                policy.name == alter.name.value && policy.relation == relation.oid.value()
            })
            .cloned();
        let Some(mut meta) = policy else {
            return Err(DbError::new(
                "42704",
                format!(
                    "policy \"{}\" for table \"{}\" does not exist",
                    alter.name.value, relation.name
                ),
            ));
        };
        if let Some(new_name) = &alter.new_name {
            meta.name = new_name.value.clone();
        }
        if let Some(roles) = &alter.roles {
            meta.roles = roles.iter().map(|role| role.value.clone()).collect();
        }
        if let Some(using) = &alter.using {
            meta.qual = Some(rusty_sql::deparse_expr(using));
        }
        if let Some(with_check) = &alter.with_check {
            meta.with_check = Some(rusty_sql::deparse_expr(with_check));
        }
        self.delete_system_row_by_oid(PG_POLICY_RELATION, meta.oid, snapshot, xid, command_id)?;
        self.insert_policy_row(&meta, xid, command_id)?;
        self.ddl.policies.insert(meta.oid, meta);
        self.persist_ddl()?;
        Ok(QueryResult::command("ALTER POLICY"))
    }

    fn insert_policy_row(
        &mut self,
        meta: &PolicyMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let command = match meta.command.as_str() {
            "SELECT" => "r",
            "INSERT" => "a",
            "UPDATE" => "w",
            "DELETE" => "d",
            _ => "*",
        };
        let roles = if meta.roles.is_empty() {
            "{0}".to_owned()
        } else {
            let mut oids = Vec::new();
            for role in &meta.roles {
                oids.push(self.require_role_oid(role)?.value().to_string());
            }
            format!("{{{}}}", oids.join(","))
        };
        self.insert_system_row(
            PG_POLICY_RELATION,
            &[
                ("oid", Datum::Oid(meta.oid)),
                ("polname", Datum::Text(meta.name.clone())),
                ("polrelid", Datum::Oid(meta.relation)),
                ("polcmd", Datum::Text(command.to_owned())),
                ("polpermissive", Datum::Bool(meta.permissive)),
                ("polroles", Datum::Text(roles)),
                (
                    "polqual",
                    meta.qual
                        .as_ref()
                        .map_or(Datum::Null, |text| Datum::Text(text.clone())),
                ),
                (
                    "polwithcheck",
                    meta.with_check
                        .as_ref()
                        .map_or(Datum::Null, |text| Datum::Text(text.clone())),
                ),
            ],
            xid,
            command_id,
        )
    }

    // -----------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------

    /// Builds the column list of a view from its planned query and optional
    /// column aliases.
    fn view_columns(
        &mut self,
        query: &SelectStmt,
        aliases: &[rusty_sql::ast::Ident],
        session_id: i32,
    ) -> Result<Vec<(String, u32)>, DbError> {
        let plan = self.plan(&Statement::Select(query.clone()), session_id)?;
        let schema = plan.schema();
        if aliases.len() > schema.len() {
            return Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "CREATE VIEW specifies more column names than columns",
            ));
        }
        Ok(schema
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let name = aliases
                    .get(index)
                    .map(|alias| alias.value.clone())
                    .unwrap_or_else(|| column.name.clone());
                (name, column.type_oid)
            })
            .collect())
    }

    fn create_view(
        &mut self,
        create: &CreateViewStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        session_id: i32,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        let existing = self.catalog.relation_in(namespace, &name).cloned().ok();
        if let Some(existing) = &existing {
            if !(create.or_replace && existing.relkind == RelKind::View) {
                return Err(DbError::new(
                    "42P07",
                    format!("relation \"{name}\" already exists"),
                ));
            }
        }
        let columns = self.view_columns(&create.query, &create.columns, session_id)?;
        let query_text = rusty_sql::deparse_statement(&Statement::Select((*create.query).clone()));
        let mut referenced = Vec::new();
        collect_select_relations(&create.query, &mut referenced);
        let mut dependencies = Vec::new();
        for reference in referenced {
            if let Ok(relation) = self.resolve_relation(&reference)
                && !dependencies.contains(&relation.oid.value())
            {
                dependencies.push(relation.oid.value());
            }
        }
        let owner = self.owner_oid(user);
        let oid = match existing {
            Some(existing) => {
                let mut updated = existing.clone();
                updated.owner = owner;
                updated.columns = columns
                    .iter()
                    .enumerate()
                    .map(|(index, (column_name, type_oid))| {
                        Attribute::new(
                            column_name,
                            Oid::new(*type_oid),
                            i16::try_from(index + 1).unwrap_or(i16::MAX),
                        )
                        .map_err(catalog_error)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                self.catalog
                    .replace_relation(updated)
                    .map_err(catalog_error)?;
                self.delete_attribute_rows(existing.oid, snapshot, xid, command_id)?;
                let relation = self
                    .catalog
                    .relation_by_oid(existing.oid)
                    .map_err(catalog_error)?
                    .clone();
                for attribute in relation.visible_attributes() {
                    self.insert_attribute_row(existing.oid, attribute, xid, command_id)?;
                }
                self.delete_relation_rewrite_rows(existing.oid, snapshot, xid, command_id)?;
                existing.oid
            }
            None => {
                let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
                let mut relation = Relation::new(oid, &name, namespace, RelKind::View, owner)
                    .map_err(catalog_error)?;
                for (index, (column_name, type_oid)) in columns.iter().enumerate() {
                    let attribute = Attribute::new(
                        column_name,
                        Oid::new(*type_oid),
                        i16::try_from(index + 1).unwrap_or(i16::MAX),
                    )
                    .map_err(catalog_error)?;
                    relation.columns.push(attribute);
                }
                self.catalog.add_relation(relation).map_err(catalog_error)?;
                if xid.is_normal() {
                    self.pending_relations.insert(oid.value(), xid.as_u32());
                }
                self.write_relation_rows(oid, xid, command_id)?;
                oid
            }
        };
        self.insert_view_rewrite_row(oid, &query_text, xid, command_id)?;
        self.ddl.views.insert(
            oid.value(),
            ViewMeta {
                oid: oid.value(),
                query: query_text,
                materialized: false,
                populated: true,
                dependencies,
            },
        );
        self.persist_relations()?;
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE VIEW"))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_table_as(
        &mut self,
        create: &CreateTableAsStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        if create.execute.is_some() {
            return Err(DbError::feature_not_supported("CREATE TABLE AS EXECUTE"));
        }
        let requested = create
            .using
            .as_ref()
            .map_or(access_method, |method| method.value.as_str());
        let method = match requested {
            "heap" => AccessMethod::Heap,
            "rustycolumnar" | "columnar" => AccessMethod::Columnar,
            other => {
                return Err(DbError::new(
                    "42704",
                    format!("access method \"{other}\" does not exist"),
                ));
            }
        };
        if create.on_commit.is_some() && !create.temporary {
            return Err(DbError::new(
                "42P16",
                "ON COMMIT can only be used on temporary tables",
            ));
        }
        let on_commit = OnCommitAction::parse(create.on_commit.as_deref())?;
        let owner = self.owner_oid(user);
        let namespace = if create.temporary {
            let namespace_name = format!("pg_temp_{session_id}");
            let oid = match self.catalog.namespace(&namespace_name) {
                Ok(namespace) => namespace.oid,
                Err(_) => {
                    let oid = self
                        .catalog
                        .create_namespace(&namespace_name, BOOTSTRAP_SUPERUSER)
                        .map_err(catalog_error)?;
                    self.insert_system_row(
                        PG_NAMESPACE_RELATION,
                        &[
                            ("oid", Datum::Oid(oid.value())),
                            ("nspname", Datum::Text(namespace_name.clone())),
                            ("nspowner", Datum::Oid(BOOTSTRAP_SUPERUSER.value())),
                        ],
                        xid,
                        command_id,
                    )?;
                    oid
                }
            };
            self.temp_namespaces.insert(session_id, namespace_name);
            oid
        } else {
            self.resolve_namespace(&create.name)?
        };
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if self.catalog.relation_in(namespace, &name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE AS"));
            }
            return Err(DbError::new(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }
        let columns = self.view_columns(&create.query, &create.columns, session_id)?;
        let populated = create.with_data.unwrap_or(true);
        let rows = if populated {
            self.query_rows(
                &create.query,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                user,
            )?
        } else {
            Vec::new()
        };
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut relation =
            Relation::new(oid, &name, namespace, RelKind::Table, owner).map_err(catalog_error)?;
        relation.options = method.catalog_options();
        for (index, (column_name, type_oid)) in columns.iter().enumerate() {
            relation.columns.push(
                Attribute::new(
                    column_name,
                    Oid::new(*type_oid),
                    i16::try_from(index + 1).unwrap_or(i16::MAX),
                )
                .map_err(catalog_error)?,
            );
        }
        self.catalog.add_relation(relation).map_err(catalog_error)?;
        if xid.is_normal() {
            self.pending_relations.insert(oid.value(), xid.as_u32());
        }
        let storage = match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                let table = create_heap_storage(&self.data_dir, oid.value(), &path)?;
                TableStorage::Heap(Box::new(table))
            }
            AccessMethod::Columnar => {
                let path = columnar_path(&self.data_dir, oid.value());
                TableStorage::Columnar(Box::new(
                    ColumnarTable::create(&path, columns.len(), ColumnarOptions::default())
                        .map_err(columnar_error)?,
                ))
            }
        };
        self.relations.insert(oid.value(), storage);
        self.write_relation_rows(oid, xid, command_id)?;
        self.persist_relations()?;
        self.persist_ddl()?;
        if create.temporary {
            self.temporary
                .entry(session_id)
                .or_default()
                .insert(oid.value());
            if on_commit != OnCommitAction::PreserveRows {
                self.temp_on_commit.insert(oid.value(), on_commit);
            }
            if xid != TransactionId::INVALID {
                self.temp_create_xids.insert(oid.value(), xid.as_u32());
            }
        }
        let inserted = rows.len();
        self.insert_rows_into_storage(oid, &rows, xid, command_id)?;
        Ok(if populated {
            QueryResult::command(format!("SELECT {inserted}"))
        } else {
            QueryResult::command("CREATE TABLE AS")
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn create_materialized_view(
        &mut self,
        create: &CreateMaterializedViewStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let requested = create
            .using
            .as_ref()
            .map_or(access_method, |method| method.value.as_str());
        let method = match requested {
            "heap" => AccessMethod::Heap,
            "rustycolumnar" | "columnar" => AccessMethod::Columnar,
            other => {
                return Err(DbError::new(
                    "42704",
                    format!("access method \"{other}\" does not exist"),
                ));
            }
        };
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if self.catalog.relation_in(namespace, &name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE MATERIALIZED VIEW"));
            }
            return Err(DbError::new(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }
        let columns = self.view_columns(&create.query, &create.columns, session_id)?;
        let query_text = rusty_sql::deparse_statement(&Statement::Select((*create.query).clone()));
        let mut referenced = Vec::new();
        collect_select_relations(&create.query, &mut referenced);
        let mut dependencies = Vec::new();
        for reference in referenced {
            if let Ok(relation) = self.resolve_relation(&reference)
                && !dependencies.contains(&relation.oid.value())
            {
                dependencies.push(relation.oid.value());
            }
        }
        let owner = self.owner_oid(user);
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut relation = Relation::new(oid, &name, namespace, RelKind::MaterializedView, owner)
            .map_err(catalog_error)?;
        relation.options = method.catalog_options();
        for (index, (column_name, type_oid)) in columns.iter().enumerate() {
            relation.columns.push(
                Attribute::new(
                    column_name,
                    Oid::new(*type_oid),
                    i16::try_from(index + 1).unwrap_or(i16::MAX),
                )
                .map_err(catalog_error)?,
            );
        }
        self.catalog.add_relation(relation).map_err(catalog_error)?;
        if xid.is_normal() {
            self.pending_relations.insert(oid.value(), xid.as_u32());
        }
        let storage = match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                let table = create_heap_storage(&self.data_dir, oid.value(), &path)?;
                TableStorage::Heap(Box::new(table))
            }
            AccessMethod::Columnar => {
                let path = columnar_path(&self.data_dir, oid.value());
                TableStorage::Columnar(Box::new(
                    ColumnarTable::create(&path, columns.len(), ColumnarOptions::default())
                        .map_err(columnar_error)?,
                ))
            }
        };
        self.relations.insert(oid.value(), storage);
        self.write_relation_rows(oid, xid, command_id)?;
        let populated = create.with_data.unwrap_or(true);
        self.ddl.views.insert(
            oid.value(),
            ViewMeta {
                oid: oid.value(),
                query: query_text.clone(),
                materialized: true,
                populated,
                dependencies,
            },
        );
        self.persist_relations()?;
        self.persist_ddl()?;
        if populated {
            let rows = self.query_rows(
                &create.query,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                user,
            )?;
            self.insert_rows_into_storage(oid, &rows, xid, command_id)?;
        }
        Ok(QueryResult::command("CREATE MATERIALIZED VIEW"))
    }

    /// Runs a `SELECT` query and materializes its result rows.
    fn query_rows(
        &mut self,
        query: &SelectStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        user: &str,
    ) -> Result<Vec<Vec<Datum>>, DbError> {
        let query = self.rewrite_sequence_statement(&Statement::Select(query.clone()), session_id)?;
        let plan = self.plan(&query, session_id)?;
        let (batches, _) = self.execute_plan(
            &plan,
            &[],
            snapshot,
            xid,
            command_id,
            batch_size.max(1),
            None,
            session_id,
            user,
        )?;
        Ok(batch_rows(&batches))
    }

    fn insert_rows_into_storage(
        &mut self,
        oid: Oid,
        rows: &[Vec<Datum>],
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        let method = self.relation_method(oid)?;
        let table = ensure_storage(&mut self.relations, &self.data_dir, oid, method)?;
        match table {
            TableStorage::Heap(table) => {
                for row in rows {
                    table
                        .insert(HeapTupleHeader::new(xid, command_id), row)
                        .map_err(heap_error)?;
                }
            }
            TableStorage::Columnar(table) => {
                for row in rows {
                    table
                        .insert_mvcc(xid, command_id, std::slice::from_ref(row))
                        .map_err(columnar_error)?;
                }
                table.flush().map_err(columnar_error)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_materialized_view(
        &mut self,
        stmt: &rusty_sql::ast::RefreshMaterializedViewStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        if stmt.concurrently && matches!(stmt.with_data, Some(false)) {
            return Err(DbError::new(
                sqlstate::SYNTAX_ERROR,
                "CONCURRENTLY and WITH NO DATA options cannot be used together",
            ));
        }
        let relation = self.resolve_relation(&stmt.name)?.clone();
        if relation.relkind != RelKind::MaterializedView {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a materialized view", relation.name),
            ));
        }
        let Some(meta) = self.ddl.views.get(&relation.oid.value()).cloned() else {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a materialized view", relation.name),
            ));
        };

        self.recreate_relation_storage(relation.oid, xid, command_id)?;

        let with_data = stmt.with_data.unwrap_or(true);
        if with_data {
            let statements = rusty_sql::parse_sql(&meta.query).map_err(|error| {
                DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    format!("stored view definition is invalid: {}", error.message),
                )
            })?;
            let Some(Statement::Select(query)) = statements.into_iter().next() else {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "stored view definition is not a SELECT",
                ));
            };
            let rows = self.query_rows(
                &query,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                user,
            )?;
            self.insert_rows_into_storage(relation.oid, &rows, xid, command_id)?;
        }
        self.rebuild_indexes_for_relation(relation.oid, snapshot, xid)?;

        if let Some(stored) = self.ddl.views.get_mut(&relation.oid.value()) {
            stored.populated = with_data;
        }
        self.persist_ddl()?;
        Ok(QueryResult::command("REFRESH MATERIALIZED VIEW"))
    }

    /// Recreates empty storage for a relation with its current schema.
    fn recreate_relation_storage(
        &mut self,
        oid: Oid,
        _xid: TransactionId,
        _command_id: CommandId,
    ) -> Result<(), DbError> {
        let relation = self
            .catalog
            .relation_by_oid(oid)
            .map_err(catalog_error)?
            .clone();
        let method = AccessMethod::from_name(&relation.options.access_method);
        if let Some(storage) = self.relations.remove(&oid.value()) {
            match storage {
                TableStorage::Heap(_) => {
                    let path = relation_path(&self.data_dir, oid.value());
                    let _ = fs::remove_file(&path);
                    for suffix in [".fsm", ".vm", ".toast"] {
                        let _ = fs::remove_file(format!("{}{suffix}", path.display()));
                    }
                }
                TableStorage::Columnar(_) => {
                    let _ = fs::remove_dir_all(columnar_path(&self.data_dir, oid.value()));
                }
            }
        }
        let columns = relation.visible_attributes().count();
        let storage = match method {
            AccessMethod::Heap => {
                let path = relation_path(&self.data_dir, oid.value());
                let table = create_heap_storage(&self.data_dir, oid.value(), &path)?;
                TableStorage::Heap(Box::new(table))
            }
            AccessMethod::Columnar => {
                let path = columnar_path(&self.data_dir, oid.value());
                TableStorage::Columnar(Box::new(
                    ColumnarTable::create(&path, columns, ColumnarOptions::default())
                        .map_err(columnar_error)?,
                ))
            }
        };
        self.relations.insert(oid.value(), storage);
        Ok(())
    }

    fn delete_attribute_rows(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let attrelid = self.system_column(PG_ATTRIBUTE_RELATION, "attrelid")?;
        let raw = relation_oid.value();
        self.delete_system_rows(
            PG_ATTRIBUTE_RELATION,
            |row| row.get(attrelid) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    fn delete_relation_rewrite_rows(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let ev_class = self.system_column(PG_REWRITE_RELATION, "ev_class")?;
        let raw = relation_oid.value();
        self.delete_system_rows(
            PG_REWRITE_RELATION,
            |row| row.get(ev_class) == Some(&Datum::Oid(raw)),
            snapshot,
            xid,
            command_id,
        )?;
        Ok(())
    }

    fn insert_view_rewrite_row(
        &mut self,
        view_oid: Oid,
        query_text: &str,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<(), DbError> {
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        self.insert_system_row(
            PG_REWRITE_RELATION,
            &[
                ("oid", Datum::Oid(oid.value())),
                ("rulename", Datum::Text("_RETURN".to_owned())),
                ("ev_class", Datum::Oid(view_oid.value())),
                ("ev_type", Datum::Text("1".to_owned())),
                ("ev_enabled", Datum::Text("O".to_owned())),
                ("is_instead", Datum::Bool(true)),
                ("ev_action", Datum::Text(query_text.to_owned())),
            ],
            xid,
            command_id,
        )
    }

    /// Expands non-materialized view references in a statement into subqueries.
    fn expand_statement_views(&self, statement: &Statement) -> Result<Statement, DbError> {
        match statement {
            Statement::Explain(explain) => {
                let mut explain = explain.clone();
                explain.statement = Box::new(self.expand_statement_views(&explain.statement)?);
                Ok(Statement::Explain(explain))
            }
            Statement::Select(select) => {
                let mut select = select.clone();
                self.expand_select_views(&mut select, 0)?;
                Ok(Statement::Select(select))
            }
            Statement::Insert(insert) => {
                if let InsertSource::Select(select) = &insert.source {
                    let mut select = select.as_ref().clone();
                    self.expand_select_views(&mut select, 0)?;
                    let mut insert = insert.clone();
                    insert.source = InsertSource::Select(Box::new(select));
                    Ok(Statement::Insert(insert))
                } else {
                    Ok(statement.clone())
                }
            }
            Statement::Update(update) => {
                let mut update = update.clone();
                for item in &mut update.from {
                    self.expand_from_item_views(item, 0)?;
                }
                Ok(Statement::Update(update))
            }
            Statement::Delete(delete) => {
                let mut delete = delete.clone();
                for item in &mut delete.using {
                    self.expand_from_item_views(item, 0)?;
                }
                Ok(Statement::Delete(delete))
            }
            _ => Ok(statement.clone()),
        }
    }

    fn expand_select_views(&self, select: &mut SelectStmt, depth: usize) -> Result<(), DbError> {
        if depth > 32 {
            return Err(DbError::new(
                "42P17",
                "infinite recursion detected in view definition",
            ));
        }
        if let Some(with) = &mut select.with {
            for cte in &mut with.ctes {
                if let Statement::Select(inner) = cte.query.as_mut() {
                    self.expand_select_views(inner, depth)?;
                }
            }
        }
        match &mut select.body {
            SelectBody::Simple(simple) => {
                for item in &mut simple.from {
                    self.expand_from_item_views(item, depth)?;
                }
            }
            SelectBody::SetOp(operation) => {
                self.expand_body_views(&mut operation.left, depth)?;
                self.expand_body_views(&mut operation.right, depth)?;
            }
            SelectBody::Nested(inner) => self.expand_select_views(inner, depth)?,
            SelectBody::Values { .. } => {}
        }
        Ok(())
    }

    fn expand_body_views(&self, body: &mut SelectBody, depth: usize) -> Result<(), DbError> {
        match body {
            SelectBody::Simple(simple) => {
                for item in &mut simple.from {
                    self.expand_from_item_views(item, depth)?;
                }
                Ok(())
            }
            SelectBody::SetOp(operation) => {
                self.expand_body_views(&mut operation.left, depth)?;
                self.expand_body_views(&mut operation.right, depth)
            }
            SelectBody::Nested(inner) => self.expand_select_views(inner, depth),
            SelectBody::Values { .. } => Ok(()),
        }
    }

    fn expand_from_item_views(&self, item: &mut FromItem, depth: usize) -> Result<(), DbError> {
        self.expand_from_relation_views(&mut item.relation, depth)?;
        for join in &mut item.joins {
            self.expand_from_relation_views(&mut join.relation, depth)?;
        }
        Ok(())
    }

    fn expand_from_relation_views(
        &self,
        relation: &mut FromRelation,
        depth: usize,
    ) -> Result<(), DbError> {
        match relation {
            FromRelation::Table { name, alias, .. } => {
                let Ok(target) = self.resolve_relation(name) else {
                    return Ok(());
                };
                let target = target.clone();
                match target.relkind {
                    RelKind::View => {
                        let Some(meta) = self.ddl.views.get(&target.oid.value()) else {
                            return Ok(());
                        };
                        if !meta.materialized {
                            let statements =
                                rusty_sql::parse_sql(&meta.query).map_err(|error| {
                                    DbError::new(
                                        sqlstate::INTERNAL_ERROR,
                                        format!(
                                            "stored view definition is invalid: {}",
                                            error.message
                                        ),
                                    )
                                })?;
                            let Some(Statement::Select(mut view_select)) =
                                statements.into_iter().next()
                            else {
                                return Err(DbError::new(
                                    sqlstate::INTERNAL_ERROR,
                                    "stored view definition is not a SELECT",
                                ));
                            };
                            self.expand_select_views(&mut view_select, depth + 1)?;
                            let view_columns: Vec<rusty_sql::ast::Ident> = self
                                .catalog
                                .relation_by_oid(target.oid)
                                .map(|relation| {
                                    relation
                                        .visible_attributes()
                                        .map(|attribute| rusty_sql::ast::Ident {
                                            value: attribute.name.clone(),
                                            quoted: false,
                                            span: rusty_sql::Span::default(),
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            let effective_alias = match alias {
                                Some(existing) => {
                                    let mut existing = existing.clone();
                                    if existing.columns.is_empty() {
                                        existing.columns = view_columns;
                                    }
                                    Some(existing)
                                }
                                None => Some(rusty_sql::ast::Alias {
                                    name: rusty_sql::ast::Ident {
                                        value: target.name.clone(),
                                        quoted: false,
                                        span: rusty_sql::Span::default(),
                                    },
                                    columns: view_columns,
                                    span: rusty_sql::Span::default(),
                                }),
                            };
                            *relation = FromRelation::Subquery {
                                query: Box::new(view_select),
                                lateral: false,
                                alias: effective_alias,
                            };
                        }
                    }
                    RelKind::MaterializedView => {
                        if let Some(meta) = self.ddl.views.get(&target.oid.value())
                            && meta.materialized
                            && !meta.populated
                        {
                            return Err(DbError::new(
                                "55000",
                                format!(
                                    "materialized view \"{}\" has not been populated",
                                    target.name
                                ),
                            )
                            .with_hint("Use the REFRESH MATERIALIZED VIEW command."));
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            FromRelation::Subquery { query, .. } => self.expand_select_views(query, depth),
            FromRelation::Function { .. } => Ok(()),
            FromRelation::TableSample { relation, .. } => {
                self.expand_from_relation_views(relation, depth)?;
                Ok(())
            }
            FromRelation::RowsFrom { .. } => Ok(()),
            FromRelation::Join { item, .. } => {
                self.expand_from_relation_views(&mut item.relation, depth)?;
                for join in &mut item.joins {
                    self.expand_from_relation_views(&mut join.relation, depth)?;
                }
                Ok(())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Sequences
    // -----------------------------------------------------------------------

    fn create_sequence(
        &mut self,
        create: &CreateSequenceStmt,
        xid: TransactionId,
        command_id: CommandId,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let namespace = self.resolve_namespace(&create.name)?;
        let name = create
            .name
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_default();
        if self.catalog.relation_in(namespace, &name).is_ok() {
            if create.if_not_exists {
                return Ok(QueryResult::command("CREATE SEQUENCE"));
            }
            return Err(DbError::new(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }
        let owner = self.owner_oid(user);
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut sequence = SequenceMeta::new(oid.value());
        self.apply_sequence_options(&mut sequence, &create.options, true)?;
        self.insert_sequence_relation(&name, namespace, owner, sequence, xid, command_id)?;
        self.persist_relations()?;
        self.persist_ddl()?;
        Ok(QueryResult::command("CREATE SEQUENCE"))
    }

    /// Adds a sequence relation to the catalog, its system rows and DDL state.
    fn insert_sequence_relation(
        &mut self,
        name: &str,
        namespace: Oid,
        owner: Oid,
        sequence: SequenceMeta,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<Oid, DbError> {
        let oid = Oid::new(sequence.oid);
        let mut relation = Relation::new(oid, name, namespace, RelKind::Sequence, owner)
            .map_err(catalog_error)?;
        for (index, (column_name, type_oid)) in [
            ("last_value", oid::OID_INT8),
            ("log_cnt", oid::OID_INT8),
            ("is_called", oid::OID_BOOL),
        ]
        .into_iter()
        .enumerate()
        {
            relation.columns.push(
                Attribute::new(
                    column_name,
                    Oid::new(type_oid),
                    i16::try_from(index + 1).unwrap_or(i16::MAX),
                )
                .map_err(catalog_error)?,
            );
        }
        self.catalog
            .add_relation(relation)
            .map_err(catalog_error)?;
        if xid.is_normal() {
            self.pending_relations.insert(oid.value(), xid.as_u32());
        }
        self.write_relation_rows(oid, xid, command_id)?;
        self.ddl.sequences.insert(oid.value(), sequence);
        Ok(oid)
    }

    /// Creates the implicit sequence owned by a column (identity or serial)
    /// and returns the default expression text for the column.
    #[allow(clippy::too_many_arguments)]
    fn create_owned_column_sequence(
        &mut self,
        namespace: Oid,
        table_name: &str,
        column_name: &str,
        owner: Oid,
        table_oid: Oid,
        attnum: i16,
        type_oid: u32,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<String, DbError> {
        let oid = self.catalog.allocate_oid().map_err(catalog_error)?;
        let mut sequence = SequenceMeta::new(oid.value());
        let cast_suffix = match type_oid {
            oid::OID_INT2 => {
                sequence.data_type = oid::OID_INT2;
                sequence.max_value = i64::from(i16::MAX);
                "::smallint"
            }
            oid::OID_INT4 => {
                sequence.data_type = oid::OID_INT4;
                sequence.max_value = i64::from(i32::MAX);
                "::integer"
            }
            oid::OID_INT8 => {
                sequence.data_type = oid::OID_INT8;
                sequence.max_value = i64::MAX;
                ""
            }
            _ => {
                return Err(DbError::new(
                    "42804",
                    "identity column type must be smallint, integer, or bigint",
                ));
            }
        };
        sequence.owned_by = Some((table_oid.value(), attnum));
        let base_name = format!("{table_name}_{column_name}_seq");
        let mut sequence_name = base_name.clone();
        let mut suffix = 1u32;
        while self.catalog.relation_in(namespace, &sequence_name).is_ok() {
            sequence_name = format!("{base_name}{suffix}");
            suffix += 1;
        }
        let schema_name = self
            .catalog
            .namespace_by_oid(namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        self.insert_sequence_relation(
            &sequence_name,
            namespace,
            owner,
            sequence,
            xid,
            command_id,
        )?;
        Ok(format!(
            "nextval('{schema_name}.{sequence_name}'::regclass){cast_suffix}"
        ))
    }

    fn apply_sequence_options(
        &mut self,
        sequence: &mut SequenceMeta,
        options: &[rusty_sql::ast::SequenceOption],
        creating: bool,
    ) -> Result<(), DbError> {
        let mut start_set = false;
        for option in options {
            match &option.kind {
                SequenceOptionKind::DataType(type_name) => {
                    let (_, exec_oid) = self.resolve_declared_type(&type_name.words)?;
                    let (min, max) = match exec_oid {
                        oid::OID_INT2 => (i64::from(i16::MIN), i64::from(i16::MAX)),
                        oid::OID_INT4 => (i64::from(i32::MIN), i64::from(i32::MAX)),
                        oid::OID_INT8 => (i64::MIN, i64::MAX),
                        _ => {
                            return Err(DbError::new(
                                "42804",
                                format!(
                                    "type {} is not an integer type",
                                    type_name.words.join(" ")
                                ),
                            ));
                        }
                    };
                    sequence.data_type = exec_oid;
                    sequence.min_value = 1;
                    sequence.max_value = max;
                    let _ = min;
                }
                SequenceOptionKind::Increment(value) => {
                    sequence.increment = eval_i64_expr(value)?;
                    if sequence.increment == 0 {
                        return Err(DbError::new("22023", "INCREMENT must not be zero"));
                    }
                }
                SequenceOptionKind::MinValue(Some(value)) => {
                    sequence.min_value = eval_i64_expr(value)?;
                }
                SequenceOptionKind::MinValue(None) => {
                    sequence.min_value = if sequence.increment >= 0 { 1 } else { i64::MIN };
                }
                SequenceOptionKind::MaxValue(Some(value)) => {
                    sequence.max_value = eval_i64_expr(value)?;
                }
                SequenceOptionKind::MaxValue(None) => {
                    sequence.max_value = if sequence.increment >= 0 {
                        i64::MAX
                    } else {
                        -1
                    };
                }
                SequenceOptionKind::Start(value) => {
                    sequence.start = eval_i64_expr(value)?;
                    start_set = true;
                    if creating {
                        sequence.last_value = sequence.start;
                        sequence.is_called = false;
                    }
                }
                SequenceOptionKind::Cache(value) => {
                    sequence.cache = eval_i64_expr(value)?;
                    if sequence.cache <= 0 {
                        return Err(DbError::new("22023", "CACHE must be greater than zero"));
                    }
                }
                SequenceOptionKind::Cycle(cycle) => sequence.cycle = *cycle,
                SequenceOptionKind::OwnedBy(target) => {
                    sequence.owned_by = match target {
                        Some(target) => {
                            let parts = &target.parts;
                            if parts.len() < 2 {
                                return Err(DbError::new(
                                    sqlstate::SYNTAX_ERROR,
                                    "OWNED BY requires table.column",
                                ));
                            }
                            let table_name = ObjectName {
                                parts: parts[..parts.len() - 1].to_vec(),
                                span: target.span,
                            };
                            let column_name = parts[parts.len() - 1].value.clone();
                            let relation = self.resolve_relation(&table_name)?.clone();
                            let attribute = relation
                                .attribute(&column_name)
                                .map_err(|_| DbError::undefined_column(&column_name))?;
                            Some((relation.oid.value(), attribute.attnum))
                        }
                        None => None,
                    };
                }
                SequenceOptionKind::Restart(value) => {
                    sequence.last_value = match value {
                        Some(expr) => eval_i64_expr(expr)?,
                        None => sequence.start,
                    };
                    sequence.is_called = false;
                }
            }
        }
        if !creating && start_set {
            // START only sets the default for future RESTARTs.
        }
        if sequence.min_value >= sequence.max_value {
            return Err(DbError::new("22023", "MINVALUE must be less than MAXVALUE"));
        }
        if sequence.start < sequence.min_value || sequence.start > sequence.max_value {
            return Err(DbError::new(
                "22023",
                format!("START value ({}) is out of bounds", sequence.start),
            ));
        }
        Ok(())
    }

    fn alter_sequence(
        &mut self,
        alter: &AlterSequenceStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
    ) -> Result<QueryResult, DbError> {
        let relation = match self.resolve_relation(&alter.name) {
            Ok(relation) => relation.clone(),
            Err(error) => {
                if alter.if_exists {
                    return Ok(QueryResult::command("ALTER SEQUENCE"));
                }
                return Err(error);
            }
        };
        if relation.relkind != RelKind::Sequence {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a sequence", relation.name),
            ));
        }
        let oid = relation.oid.value();
        let mut sequence = self
            .ddl
            .sequences
            .get(&oid)
            .cloned()
            .unwrap_or_else(|| SequenceMeta::new(oid));
        self.apply_sequence_options(&mut sequence, &alter.options, false)?;
        self.ddl.sequences.insert(oid, sequence);
        self.persist_ddl()?;
        let _ = (snapshot, xid, command_id);
        Ok(QueryResult::command("ALTER SEQUENCE"))
    }

    /// Rewrites sequence function calls in a statement into literal values.
    ///
    /// The executor has no access to the engine's mutable DDL state, so
    /// sequence calls are evaluated here, before planning, and replaced by a
    /// `bigint` constant. `session_id` keys the per-session values used by
    /// `currval` and `lastval`.
    fn rewrite_sequence_statement(
        &mut self,
        statement: &Statement,
        session_id: i32,
    ) -> Result<Statement, DbError> {
        let mut statement = statement.clone();
        self.rewrite_sequence_in_statement(&mut statement, session_id)?;
        Ok(statement)
    }

    fn rewrite_sequence_in_statement(
        &mut self,
        statement: &mut Statement,
        session_id: i32,
    ) -> Result<(), DbError> {
        match statement {
            Statement::Select(select) => self.rewrite_sequence_in_select(select, session_id),
            Statement::Insert(insert) => {
                if let Some(with) = &mut insert.with {
                    self.rewrite_sequence_in_with(with, session_id)?;
                }
                match &mut insert.source {
                    InsertSource::Values(rows) => {
                        for row in rows {
                            for expr in row {
                                self.rewrite_sequence_in_expr(expr, session_id)?;
                            }
                        }
                    }
                    InsertSource::Select(select) => {
                        self.rewrite_sequence_in_select(select, session_id)?;
                    }
                    InsertSource::DefaultValues => {}
                }
                if let Some(conflict) = &mut insert.on_conflict {
                    if let Some(target_where) = &mut conflict.target_where {
                        self.rewrite_sequence_in_expr(target_where, session_id)?;
                    }
                    match &mut conflict.action {
                        rusty_sql::ast::ConflictAction::DoNothing => {}
                        rusty_sql::ast::ConflictAction::DoUpdate {
                            assignments,
                            where_clause,
                        } => {
                            for assignment in assignments {
                                self.rewrite_sequence_in_expr(&mut assignment.value, session_id)?;
                            }
                            if let Some(where_clause) = where_clause {
                                self.rewrite_sequence_in_expr(where_clause, session_id)?;
                            }
                        }
                    }
                }
                self.rewrite_sequence_in_targets(&mut insert.returning, session_id)
            }
            Statement::Update(update) => {
                if let Some(with) = &mut update.with {
                    self.rewrite_sequence_in_with(with, session_id)?;
                }
                for assignment in &mut update.assignments {
                    self.rewrite_sequence_in_expr(&mut assignment.value, session_id)?;
                    for subscript in &mut assignment.subscripts {
                        if let Some(lower) = &mut subscript.lower {
                            self.rewrite_sequence_in_expr(lower, session_id)?;
                        }
                        if let Some(upper) = &mut subscript.upper {
                            self.rewrite_sequence_in_expr(upper, session_id)?;
                        }
                    }
                }
                for item in &mut update.from {
                    self.rewrite_sequence_in_from_item(item, session_id)?;
                }
                if let Some(selection) = &mut update.selection {
                    self.rewrite_sequence_in_expr(selection, session_id)?;
                }
                self.rewrite_sequence_in_targets(&mut update.returning, session_id)
            }
            Statement::Delete(delete) => {
                if let Some(with) = &mut delete.with {
                    self.rewrite_sequence_in_with(with, session_id)?;
                }
                for item in &mut delete.using {
                    self.rewrite_sequence_in_from_item(item, session_id)?;
                }
                if let Some(selection) = &mut delete.selection {
                    self.rewrite_sequence_in_expr(selection, session_id)?;
                }
                self.rewrite_sequence_in_targets(&mut delete.returning, session_id)
            }
            Statement::Merge(merge) => {
                if let Some(with) = &mut merge.with {
                    self.rewrite_sequence_in_with(with, session_id)?;
                }
                self.rewrite_sequence_in_from_relation(&mut merge.source, session_id)?;
                self.rewrite_sequence_in_expr(&mut merge.on, session_id)?;
                for when in &mut merge.whens {
                    if let Some(condition) = &mut when.condition {
                        self.rewrite_sequence_in_expr(condition, session_id)?;
                    }
                    match &mut when.action {
                        rusty_sql::ast::MergeAction::Update { assignments } => {
                            for assignment in assignments {
                                self.rewrite_sequence_in_expr(&mut assignment.value, session_id)?;
                            }
                        }
                        rusty_sql::ast::MergeAction::Insert { values, .. } => {
                            for value in values {
                                self.rewrite_sequence_in_expr(value, session_id)?;
                            }
                        }
                        rusty_sql::ast::MergeAction::Delete
                        | rusty_sql::ast::MergeAction::DoNothing => {}
                    }
                }
                self.rewrite_sequence_in_targets(&mut merge.returning, session_id)
            }
            _ => Ok(()),
        }
    }

    fn rewrite_sequence_in_with(
        &mut self,
        with: &mut rusty_sql::ast::WithClause,
        session_id: i32,
    ) -> Result<(), DbError> {
        for cte in &mut with.ctes {
            self.rewrite_sequence_in_statement(&mut cte.query, session_id)?;
        }
        Ok(())
    }

    fn rewrite_sequence_in_select(
        &mut self,
        select: &mut SelectStmt,
        session_id: i32,
    ) -> Result<(), DbError> {
        if let Some(with) = &mut select.with {
            self.rewrite_sequence_in_with(with, session_id)?;
        }
        self.rewrite_sequence_in_body(&mut select.body, session_id)?;
        for item in &mut select.order_by {
            self.rewrite_sequence_in_expr(&mut item.expr, session_id)?;
        }
        if let Some(limit) = &mut select.limit {
            self.rewrite_sequence_in_expr(limit, session_id)?;
        }
        if let Some(offset) = &mut select.offset {
            self.rewrite_sequence_in_expr(offset, session_id)?;
        }
        if let Some(fetch) = &mut select.fetch
            && let Some(count) = &mut fetch.count
        {
            self.rewrite_sequence_in_expr(count, session_id)?;
        }
        Ok(())
    }

    fn rewrite_sequence_in_body(
        &mut self,
        body: &mut SelectBody,
        session_id: i32,
    ) -> Result<(), DbError> {
        match body {
            SelectBody::Simple(simple) => {
                for target in &mut simple.targets {
                    if let rusty_sql::ast::SelectItemKind::Expr(expr) = &mut target.kind {
                        self.rewrite_sequence_in_expr(expr, session_id)?;
                    }
                }
                for item in &mut simple.from {
                    self.rewrite_sequence_in_from_item(item, session_id)?;
                }
                if let Some(selection) = &mut simple.selection {
                    self.rewrite_sequence_in_expr(selection, session_id)?;
                }
                for item in &mut simple.group_by {
                    self.rewrite_sequence_in_group_by(item, session_id)?;
                }
                if let Some(having) = &mut simple.having {
                    self.rewrite_sequence_in_expr(having, session_id)?;
                }
                for window in &mut simple.window {
                    self.rewrite_sequence_in_window(&mut window.spec, session_id)?;
                }
                Ok(())
            }
            SelectBody::SetOp(set_op) => {
                self.rewrite_sequence_in_body(&mut set_op.left, session_id)?;
                self.rewrite_sequence_in_body(&mut set_op.right, session_id)
            }
            SelectBody::Nested(select) => self.rewrite_sequence_in_select(select, session_id),
            SelectBody::Values { rows, .. } => {
                for row in rows {
                    for expr in row {
                        self.rewrite_sequence_in_expr(expr, session_id)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn rewrite_sequence_in_targets(
        &mut self,
        targets: &mut [rusty_sql::ast::SelectItem],
        session_id: i32,
    ) -> Result<(), DbError> {
        for target in targets {
            if let rusty_sql::ast::SelectItemKind::Expr(expr) = &mut target.kind {
                self.rewrite_sequence_in_expr(expr, session_id)?;
            }
        }
        Ok(())
    }

    fn rewrite_sequence_in_group_by(
        &mut self,
        item: &mut rusty_sql::ast::GroupByItem,
        session_id: i32,
    ) -> Result<(), DbError> {
        match &mut item.kind {
            rusty_sql::ast::GroupByItemKind::Expr(expr) => {
                self.rewrite_sequence_in_expr(expr, session_id)
            }
            rusty_sql::ast::GroupByItemKind::GroupingSets(items)
            | rusty_sql::ast::GroupByItemKind::Rollup(items)
            | rusty_sql::ast::GroupByItemKind::Cube(items) => {
                for item in items {
                    self.rewrite_sequence_in_group_by(item, session_id)?;
                }
                Ok(())
            }
            rusty_sql::ast::GroupByItemKind::Empty => Ok(()),
        }
    }

    fn rewrite_sequence_in_window(
        &mut self,
        window: &mut rusty_sql::ast::WindowSpec,
        session_id: i32,
    ) -> Result<(), DbError> {
        for expr in &mut window.partition_by {
            self.rewrite_sequence_in_expr(expr, session_id)?;
        }
        for item in &mut window.order_by {
            self.rewrite_sequence_in_expr(&mut item.expr, session_id)?;
        }
        Ok(())
    }

    fn rewrite_sequence_in_from_item(
        &mut self,
        item: &mut rusty_sql::ast::FromItem,
        session_id: i32,
    ) -> Result<(), DbError> {
        self.rewrite_sequence_in_from_relation(&mut item.relation, session_id)?;
        for join in &mut item.joins {
            self.rewrite_sequence_in_from_relation(&mut join.relation, session_id)?;
            if let rusty_sql::ast::JoinConstraint::On(condition) = &mut join.constraint {
                self.rewrite_sequence_in_expr(condition, session_id)?;
            }
        }
        Ok(())
    }

    fn rewrite_sequence_in_from_relation(
        &mut self,
        relation: &mut FromRelation,
        session_id: i32,
    ) -> Result<(), DbError> {
        match relation {
            FromRelation::Table { .. } => Ok(()),
            FromRelation::Subquery { query, .. } => {
                self.rewrite_sequence_in_select(query, session_id)
            }
            FromRelation::Function { call, .. } => {
                self.rewrite_sequence_in_expr(call, session_id)
            }
            FromRelation::TableSample {
                relation,
                percent,
                repeatable,
                ..
            } => {
                self.rewrite_sequence_in_from_relation(relation, session_id)?;
                self.rewrite_sequence_in_expr(percent, session_id)?;
                if let Some(repeatable) = repeatable {
                    self.rewrite_sequence_in_expr(repeatable, session_id)?;
                }
                Ok(())
            }
            FromRelation::RowsFrom { functions, .. } => {
                for call in functions {
                    self.rewrite_sequence_in_expr(call, session_id)?;
                }
                Ok(())
            }
            FromRelation::Join { item, .. } => self.rewrite_sequence_in_from_item(item, session_id),
        }
    }

    fn rewrite_sequence_in_expr(
        &mut self,
        expr: &mut Expr,
        session_id: i32,
    ) -> Result<(), DbError> {
        let _sequence_call: Option<()> = match &mut expr.kind {
            ExprKind::Function(call) => {
                for arg in &mut call.args {
                    let rusty_sql::ast::FunctionArg::Expr(arg_expr) = arg;
                    self.rewrite_sequence_in_expr(arg_expr, session_id)?;
                }
                for item in &mut call.order_by {
                    self.rewrite_sequence_in_expr(&mut item.expr, session_id)?;
                }
                for item in &mut call.within_group {
                    self.rewrite_sequence_in_expr(&mut item.expr, session_id)?;
                }
                if let Some(filter) = &mut call.filter {
                    self.rewrite_sequence_in_expr(filter, session_id)?;
                }
                if let Some(over) = &mut call.over
                    && let rusty_sql::ast::WindowRef::Spec(spec) = over.as_mut()
                {
                    self.rewrite_sequence_in_window(spec, session_id)?;
                }
                let name = call
                    .name
                    .parts
                    .last()
                    .map(|ident| ident.value.to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(name.as_str(), "nextval" | "currval" | "setval") {
                    if let Some(rusty_sql::ast::FunctionArg::Expr(first)) = call.args.first() {
                        if let Some(target) = sequence_target_from_expr(first) {
                            let relation = self.resolve_sequence_relation(&target)?;
                            let oid = relation.oid.value();
                            let span = first.span;
                            if let Some(rusty_sql::ast::FunctionArg::Expr(first)) =
                                call.args.first_mut()
                            {
                                first.kind = sequence_oid_literal(oid, span);
                            }
                        }
                    }
                }
                None
            }
            ExprKind::Unary { expr: inner, .. }
            | ExprKind::IsNull { expr: inner, .. }
            | ExprKind::IsBool { expr: inner, .. }
            | ExprKind::IsJson { expr: inner, .. }
            | ExprKind::FieldAccess { expr: inner, .. }
            | ExprKind::Collate { expr: inner, .. }
            | ExprKind::Cast { expr: inner, .. }
            | ExprKind::Nested(inner) => {
                self.rewrite_sequence_in_expr(inner, session_id)?;
                None
            }
            ExprKind::Binary { left, right, .. }
            | ExprKind::IsDistinctFrom { left, right, .. }
            | ExprKind::NullIf { left, right } => {
                self.rewrite_sequence_in_expr(left, session_id)?;
                self.rewrite_sequence_in_expr(right, session_id)?;
                None
            }
            ExprKind::Between {
                expr: inner,
                low,
                high,
                ..
            } => {
                self.rewrite_sequence_in_expr(inner, session_id)?;
                self.rewrite_sequence_in_expr(low, session_id)?;
                self.rewrite_sequence_in_expr(high, session_id)?;
                None
            }
            ExprKind::InList { expr: inner, list, .. } => {
                self.rewrite_sequence_in_expr(inner, session_id)?;
                for item in list {
                    self.rewrite_sequence_in_expr(item, session_id)?;
                }
                None
            }
            ExprKind::InSubquery {
                expr: inner,
                subquery,
                ..
            } => {
                self.rewrite_sequence_in_expr(inner, session_id)?;
                self.rewrite_sequence_in_select(subquery, session_id)?;
                None
            }
            ExprKind::Like {
                expr: inner,
                pattern,
                escape,
                ..
            } => {
                self.rewrite_sequence_in_expr(inner, session_id)?;
                self.rewrite_sequence_in_expr(pattern, session_id)?;
                if let Some(escape) = escape {
                    self.rewrite_sequence_in_expr(escape, session_id)?;
                }
                None
            }
            ExprKind::Case(case) => {
                if let Some(operand) = &mut case.operand {
                    self.rewrite_sequence_in_expr(operand, session_id)?;
                }
                for when in &mut case.whens {
                    self.rewrite_sequence_in_expr(&mut when.condition, session_id)?;
                    self.rewrite_sequence_in_expr(&mut when.result, session_id)?;
                }
                if let Some(otherwise) = &mut case.else_result {
                    self.rewrite_sequence_in_expr(otherwise, session_id)?;
                }
                None
            }
            ExprKind::Subscript {
                expr: inner,
                lower,
                upper,
                ..
            } => {
                self.rewrite_sequence_in_expr(inner, session_id)?;
                if let Some(lower) = lower {
                    self.rewrite_sequence_in_expr(lower, session_id)?;
                }
                if let Some(upper) = upper {
                    self.rewrite_sequence_in_expr(upper, session_id)?;
                }
                None
            }
            ExprKind::Coalesce(items)
            | ExprKind::Greatest(items)
            | ExprKind::Least(items)
            | ExprKind::Grouping(items)
            | ExprKind::Array(items)
            | ExprKind::Row(items) => {
                for item in items {
                    self.rewrite_sequence_in_expr(item, session_id)?;
                }
                None
            }
            ExprKind::ArraySubquery(subquery)
            | ExprKind::Subquery(subquery)
            | ExprKind::Exists(subquery) => {
                self.rewrite_sequence_in_select(subquery, session_id)?;
                None
            }
            ExprKind::AnyAll(anyall) => {
                self.rewrite_sequence_in_expr(&mut anyall.left, session_id)?;
                match &mut anyall.right {
                    rusty_sql::ast::AnyAllRight::Array(expr) => {
                        self.rewrite_sequence_in_expr(expr, session_id)?;
                    }
                    rusty_sql::ast::AnyAllRight::Subquery(select) => {
                        self.rewrite_sequence_in_select(select, session_id)?;
                    }
                }
                None
            }
            ExprKind::Interval(interval) => {
                if let Some(precision) = &mut interval.precision {
                    self.rewrite_sequence_in_expr(precision, session_id)?;
                }
                None
            }
            ExprKind::JsonFunction(function) => {
                self.rewrite_sequence_in_expr(&mut function.context, session_id)?;
                self.rewrite_sequence_in_expr(&mut function.path, session_id)?;
                None
            }
            ExprKind::JsonTable(table) => {
                self.rewrite_sequence_in_expr(&mut table.context, session_id)?;
                self.rewrite_sequence_in_expr(&mut table.path, session_id)?;
                for column in &mut table.columns {
                    if let Some(path) = &mut column.path {
                        self.rewrite_sequence_in_expr(path, session_id)?;
                    }
                }
                None
            }
            _ => None,
        };
        Ok(())
    }

    /// Resolves a sequence reference to its relation metadata, checking that
    /// it is actually a sequence.
    fn resolve_sequence_relation(&self, target: &SequenceTarget) -> Result<Relation, DbError> {
        let relation = match target {
            SequenceTarget::Name(text) => {
                let name = parse_sequence_name(text);
                self.resolve_relation(&name)?.clone()
            }
            SequenceTarget::Oid(value) => self
                .catalog
                .relation_by_oid(Oid::new(*value))
                .map_err(|_| undefined_relation(&value.to_string()))?
                .clone(),
        };
        if relation.relkind != RelKind::Sequence {
            return Err(DbError::new(
                "42809",
                format!("\"{}\" is not a sequence", relation.name),
            ));
        }
        Ok(relation)
    }

    /// Drops index entries that do not point at a live row and rewrites each
    /// B-tree from the surviving entries.
    ///
    /// This runs once at startup, when no transaction is active: rows left by
    /// aborted transactions or superseded versions disappear, and every
    /// surviving entry belongs to a committed row.
    /// Rewrites `pg_class`/`pg_attribute` ACL rows so persisted DDL ACLs are
    /// visible through the system catalogs after restart.
    fn sync_acl_system_rows(&mut self) -> Result<(), DbError> {
        if self.ddl.acls.is_empty() && self.ddl.column_acls.is_empty() {
            return Ok(());
        }
        let xid = self.next_xid;
        self.clog
            .set_status(xid, TransactionStatus::Committed)
            .map_err(mvcc_error)?;
        self.next_xid = xid.next();
        write_next_xid(&self.next_xid_path, self.next_xid)?;
        let snapshot = Snapshot::new(
            TransactionId::FIRST_NORMAL,
            self.next_xid,
            Vec::new(),
            CommandId::FIRST,
        );
        let command_id = CommandId::FIRST;
        let rel_oids: Vec<u32> = self.ddl.acls.keys().copied().collect();
        for oid_value in rel_oids {
            let oid = Oid::new(oid_value);
            if self.catalog.relation_by_oid(oid).is_ok() {
                self.update_class_row(oid, &snapshot, xid, command_id)?;
            }
        }
        let col_keys: Vec<(u32, i16)> = self.ddl.column_acls.keys().copied().collect();
        for (relation_oid, attnum) in col_keys {
            let oid = Oid::new(relation_oid);
            let attribute = self
                .catalog
                .relation_by_oid(oid)
                .ok()
                .and_then(|relation| relation.columns.iter().find(|a| a.attnum == attnum).cloned());
            if let Some(attribute) = attribute {
                self.update_attribute_row(oid, &attribute, &snapshot, xid, command_id)?;
            }
        }
        Ok(())
    }

    fn reconcile_indexes(&mut self) -> Result<(), DbError> {
        if self.indexes.is_empty() {
            return Ok(());
        }
        let snapshot = Snapshot::new(self.next_xid, self.next_xid, Vec::new(), CommandId::MAX);
        let relation_oids: BTreeSet<u32> = self
            .indexes
            .values()
            .map(|index| index.entry.relation.value())
            .collect();
        let mut visible: BTreeMap<u32, Vec<(Vec<Datum>, u64)>> = BTreeMap::new();
        for oid in relation_oids {
            let rows =
                self.relation_rows_for_index(Oid::new(oid), &snapshot, TransactionId::INVALID)?;
            visible.insert(
                oid,
                rows.into_iter()
                    .map(|(values, tid, _)| (values, tid))
                    .collect(),
            );
        }
        for index in self.indexes.values_mut() {
            let rows = visible
                .get(&index.entry.relation.value())
                .cloned()
                .unwrap_or_default();
            let mut rebuilt = Vec::new();
            for (values, tid) in rows {
                if !index_row_matches(index, &values)? {
                    continue;
                }
                rebuilt.push(IndexRow {
                    key: index_key(index, &values)?,
                    tid,
                    xmin: TransactionId::INVALID,
                });
            }
            index.rows = rebuilt;
        }
        Ok(())
    }

    fn reindex_stmt(
        &mut self,
        reindex: &rusty_sql::ast::ReindexStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<QueryResult, DbError> {
        match reindex.target {
            None => {
                let target = reindex
                    .name
                    .as_ref()
                    .and_then(|n| n.parts.last())
                    .map(|p| p.value.clone());
                self.reindex(target.as_deref(), snapshot, xid)
            }
            Some(rusty_sql::ast::ReindexTarget::Index) => {
                let name = reindex.name.as_ref().ok_or_else(|| {
                    DbError::new(sqlstate::SYNTAX_ERROR, "REINDEX INDEX requires a name")
                })?;
                let index_name = name.parts.last().map(|p| p.value.as_str()).unwrap_or("");
                let exists = self
                    .indexes
                    .values()
                    .any(|index| index.entry.name == index_name);
                if !exists {
                    return Err(DbError::new(
                        "42P01",
                        format!("relation \"{index_name}\" does not exist"),
                    ));
                }
                self.reindex(Some(index_name), snapshot, xid)
            }
            Some(rusty_sql::ast::ReindexTarget::Table) => {
                let name = reindex.name.as_ref().ok_or_else(|| {
                    DbError::new(sqlstate::SYNTAX_ERROR, "REINDEX TABLE requires a name")
                })?;
                let relation = self.resolve_relation(name)?;
                let oids: Vec<u32> = self
                    .indexes
                    .iter()
                    .filter(|(_, index)| index.entry.relation == relation.oid)
                    .map(|(oid, _)| *oid)
                    .collect();
                self.reindex_index_oids(oids, snapshot, xid)
            }
            Some(rusty_sql::ast::ReindexTarget::Schema) => {
                let name = reindex.name.as_ref().ok_or_else(|| {
                    DbError::new(sqlstate::SYNTAX_ERROR, "REINDEX SCHEMA requires a name")
                })?;
                let schema_oid = self.resolve_schema(name)?;
                let relation_oids: std::collections::HashSet<Oid> = self
                    .catalog
                    .relations()
                    .filter(|r| r.namespace == schema_oid)
                    .map(|r| r.oid)
                    .collect();
                let oids: Vec<u32> = self
                    .indexes
                    .iter()
                    .filter(|(_, index)| relation_oids.contains(&index.entry.relation))
                    .map(|(oid, _)| *oid)
                    .collect();
                self.reindex_index_oids(oids, snapshot, xid)
            }
            Some(rusty_sql::ast::ReindexTarget::Database) => {
                let name = reindex.name.as_ref().ok_or_else(|| {
                    DbError::new(sqlstate::SYNTAX_ERROR, "REINDEX DATABASE requires a name")
                })?;
                let db_name = name.parts.last().map(|p| p.value.as_str()).unwrap_or("");
                self.catalog.database(db_name).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_CATALOG_NAME,
                        format!("database \"{db_name}\" does not exist"),
                    )
                })?;
                self.reindex(None, snapshot, xid)
            }
            Some(rusty_sql::ast::ReindexTarget::System) => {
                let name = reindex.name.as_ref().ok_or_else(|| {
                    DbError::new(sqlstate::SYNTAX_ERROR, "REINDEX SYSTEM requires a name")
                })?;
                let db_name = name.parts.last().map(|p| p.value.as_str()).unwrap_or("");
                self.catalog.database(db_name).map_err(|_| {
                    DbError::new(
                        sqlstate::INVALID_CATALOG_NAME,
                        format!("database \"{db_name}\" does not exist"),
                    )
                })?;
                Ok(QueryResult::command("REINDEX"))
            }
        }
    }

    /// Rebuilds the B-tree of one index, or every index, from visible rows.
    fn reindex(
        &mut self,
        target: Option<&str>,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<QueryResult, DbError> {
        let oids: Vec<u32> = self
            .indexes
            .iter()
            .filter(|(_, index)| {
                target.is_none_or(|name| {
                    index.entry.name == name
                        || self
                            .catalog
                            .relation_by_oid(index.entry.relation)
                            .is_ok_and(|relation| relation.name == name)
                })
            })
            .map(|(oid, _)| *oid)
            .collect();
        if oids.is_empty() {
            if let Some(name) = target {
                return Err(DbError::new(
                    "42P01",
                    format!("relation \"{name}\" does not exist"),
                ));
            }
            return Ok(QueryResult::command("REINDEX"));
        }
        self.reindex_index_oids(oids, snapshot, xid)
    }

    fn reindex_index_oids(
        &mut self,
        oids: Vec<u32>,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<QueryResult, DbError> {
        for oid in oids {
            let Some(mut index) = self.indexes.remove(&oid) else {
                continue;
            };
            let path = index_path(&self.data_dir, oid);
            let _ = fs::remove_file(&path);
            let mut btree = BTreeIndex::create(&path, index.entry.unique).map_err(index_error)?;
            let rows = self.relation_rows_for_index(index.entry.relation, snapshot, xid)?;
            index.rows.clear();
            for (values, tid, xmin) in rows {
                if !index_row_matches(&index, &values)? {
                    continue;
                }
                let key = index_key(&index, &values)?;
                if index.entry.unique
                    && index.rows.iter().any(|existing| {
                        existing.key == key
                            && self.clog.get_status(existing.xmin) != TransactionStatus::Aborted
                    })
                {
                    return Err(unique_violation(&index.entry.name));
                }
                btree
                    .insert(&IndexStorage::key_bytes(&key), rusty_index::Tid::new(tid))
                    .map_err(index_error)?;
                index.rows.push(IndexRow { key, tid, xmin });
            }
            index.btree = btree;
            self.indexes.insert(oid, index);
        }
        Ok(QueryResult::command("REINDEX"))
    }

    /// Reads every visible row with its encoded tuple identifier and xmin.
    fn relation_rows_for_index(
        &mut self,
        relation_oid: Oid,
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<Vec<(Vec<Datum>, u64, TransactionId)>, DbError> {
        let method = self.relation_method(relation_oid)?;
        match method {
            AccessMethod::Heap => {
                let table =
                    ensure_storage(&mut self.relations, &self.data_dir, relation_oid, method)?;
                let TableStorage::Heap(table) = table else {
                    return Err(wrong_storage());
                };
                Ok(table
                    .scan(snapshot, &self.clog, xid)
                    .map_err(heap_error)?
                    .into_iter()
                    .map(|tuple| {
                        (
                            tuple.values,
                            encode_heap_tid(tuple.tid),
                            tuple.header.xmin(),
                        )
                    })
                    .collect())
            }
            AccessMethod::Columnar => {
                let table =
                    ensure_storage(&mut self.relations, &self.data_dir, relation_oid, method)?;
                let TableStorage::Columnar(table) = table else {
                    return Err(wrong_storage());
                };
                let request = ScanRequest::all(table.column_count());
                let context = MvccScan::new(snapshot, &self.clog, xid);
                let mut scan = table
                    .scan_mvcc(&request, &context)
                    .map_err(columnar_error)?;
                let mut rows = Vec::new();
                while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                    for (row, id) in batch.rows.into_iter().zip(batch.row_ids) {
                        rows.push((row, encode_row_id(id), xid));
                    }
                }
                Ok(rows)
            }
        }
    }

    fn resolve_namespace(&self, name: &ObjectName) -> Result<Oid, DbError> {
        let namespace = match name.parts.len() {
            1 => {
                for entry in &self.session_search_path {
                    if let Ok(namespace) = self.catalog.namespace(entry) {
                        return Ok(namespace.oid);
                    }
                }
                return Err(DbError::new(
                    "3F000",
                    "no schema has been selected to create in",
                ));
            }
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn select(
        &mut self,
        statement: &Statement,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        batch_size: usize,
        session_id: i32,
        user: &str,
    ) -> Result<QueryResult, DbError> {
        let statement = self.rewrite_sequence_statement(statement, session_id)?;
        let plan = self.plan(&statement, session_id)?;
        let (batches, _) = self.execute_plan(
            &plan,
            params,
            snapshot,
            xid,
            CommandId::FIRST,
            batch_size,
            None,
            session_id,
            user,
        )?;
        let fields = plan
            .schema()
            .iter()
            .map(|column| field_description(column.name.clone(), column.type_oid))
            .collect();
        let values = batch_rows(&batches);
        let tag = format!("SELECT {}", values.len());
        Ok(QueryResult::new(fields, values, tag))
    }

    /// Executes the data-modifying CTEs of `statement` and rewrites each into
    /// an ordinary `SELECT` CTE over its `RETURNING` rows.
    ///
    /// All statements run with the same snapshot and command id as the main
    /// query, so the main query sees the table state from before the
    /// statement, matching PostgreSQL's data-modifying CTE visibility rules.
    #[allow(clippy::too_many_arguments)]
    fn execute_data_modifying_ctes(
        &mut self,
        statement: &Statement,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<Statement, DbError> {
        let Some(with) = statement_with_clause(statement).cloned() else {
            return Ok(statement.clone());
        };
        for (index, cte) in with.ctes.iter().enumerate() {
            if !is_data_modifying_statement(&cte.query) {
                continue;
            }
            let has_returning = dml_returning(&cte.query).is_some_and(|items| !items.is_empty());
            if has_returning {
                continue;
            }
            let mut referenced = Vec::new();
            collect_statement_relations_impl(statement, &mut referenced, false);
            for later in with.ctes.iter().skip(index + 1) {
                collect_statement_relations(&later.query, &mut referenced);
            }
            if referenced
                .iter()
                .any(|name| object_name_is_unqualified(name, &cte.name.value))
            {
                return Err(DbError::new(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    format!(
                        "WITH query \"{}\" does not have a RETURNING clause",
                        cte.name.value
                    ),
                ));
            }
        }

        let mut rewritten = statement.clone();
        let mut prior: Vec<CommonTableExpr> = Vec::new();
        for index in 0..with.ctes.len() {
            let current = with.ctes[index].clone();
            if !is_data_modifying_statement(&current.query) {
                prior.push(current);
                continue;
            }
            let mut dml_statement = (*current.query).clone();
            attach_prior_ctes(&mut dml_statement, &prior, with.recursive);
            let result = self.run(
                &dml_statement,
                params,
                snapshot,
                xid,
                command_id,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            )?;
            let replacement = self.cte_select_statement(&result);
            if let Some(with_mut) = statement_with_clause_mut(&mut rewritten)
                && let Some(cte_mut) = with_mut.ctes.get_mut(index)
            {
                cte_mut.query = Box::new(replacement);
                if cte_mut.columns.is_empty() {
                    cte_mut.columns = result
                        .fields
                        .iter()
                        .map(|field| Ident {
                            value: field.name.clone(),
                            quoted: false,
                            span: rusty_sql::Span::default(),
                        })
                        .collect();
                }
                prior.push(cte_mut.clone());
            }
        }
        Ok(rewritten)
    }

    /// Builds a `SELECT` returning the rows of a data-modifying CTE result.
    fn cte_select_statement(&self, result: &QueryResult) -> Statement {
        let span = rusty_sql::Span::default();
        if result.fields.is_empty() {
            let target = SelectItem {
                kind: SelectItemKind::Expr(cast_expr(
                    Expr {
                        kind: ExprKind::Literal(Literal::Null),
                        span,
                    },
                    "integer",
                )),
                alias: Some(Ident {
                    value: "_no_returning".to_owned(),
                    quoted: false,
                    span,
                }),
                span,
            };
            return Statement::Select(empty_cte_select(vec![target], span));
        }
        let field_types: Vec<u32> = result
            .fields
            .iter()
            .map(|field| u32::try_from(field.type_oid).unwrap_or(oid::OID_TEXT))
            .collect();
        if result.rows.is_empty() {
            let targets = result
                .fields
                .iter()
                .enumerate()
                .map(|(index, field)| SelectItem {
                    kind: SelectItemKind::Expr(self.cte_datum_expr(
                        &Datum::Null,
                        field_types[index],
                    )),
                    alias: Some(Ident {
                        value: field.name.clone(),
                        quoted: false,
                        span,
                    }),
                    span,
                })
                .collect();
            return Statement::Select(empty_cte_select(targets, span));
        }
        let rows = result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .enumerate()
                    .map(|(index, value)| self.cte_datum_expr(value, field_types[index]))
                    .collect()
            })
            .collect();
        let alias_name = "_dml_cte_rows".to_owned();
        let columns = (0..result.fields.len())
            .map(|index| Ident {
                value: format!("c{}", index + 1),
                quoted: false,
                span,
            })
            .collect();
        let targets = result
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| SelectItem {
                kind: SelectItemKind::Expr(Expr {
                    kind: ExprKind::ColumnRef(ColumnRef {
                        parts: vec![
                            Ident {
                                value: alias_name.clone(),
                                quoted: false,
                                span,
                            },
                            Ident {
                                value: format!("c{}", index + 1),
                                quoted: false,
                                span,
                            },
                        ],
                    }),
                    span,
                }),
                alias: Some(Ident {
                    value: field.name.clone(),
                    quoted: false,
                    span,
                }),
                span,
            })
            .collect();
        let values = SelectStmt {
            with: None,
            body: SelectBody::Values { rows, span },
            order_by: Vec::new(),
            limit: None,
            offset: None,
            fetch: None,
            locking: Vec::new(),
            span,
        };
        Statement::Select(SelectStmt {
            with: None,
            body: SelectBody::Simple(Box::new(SimpleSelect {
                distinct: None,
                targets,
                into: None,
                from: vec![FromItem {
                    relation: FromRelation::Subquery {
                        query: Box::new(values),
                        lateral: false,
                        alias: Some(Alias {
                            name: Ident {
                                value: alias_name,
                                quoted: false,
                                span,
                            },
                            columns,
                            span,
                        }),
                    },
                    joins: Vec::new(),
                    span,
                }],
                selection: None,
                group_by: Vec::new(),
                having: None,
                window: Vec::new(),
                span,
            })),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            fetch: None,
            locking: Vec::new(),
            span,
        })
    }

    /// Builds an expression that reproduces a returned datum at its type.
    fn cte_datum_expr(&self, value: &Datum, type_oid: u32) -> Expr {
        let span = rusty_sql::Span::default();
        if let Datum::Array(items) = value {
            let elements = items
                .iter()
                .map(|item| self.cte_datum_expr(item, 0))
                .collect();
            return Expr {
                kind: ExprKind::Array(elements),
                span,
            };
        }
        let base = Expr {
            kind: datum_expr(value).kind,
            span,
        };
        let type_name = self.catalog.type_name(Oid::new(type_oid));
        if type_name
            .as_deref()
            .is_some_and(|name| name.ends_with("[]"))
        {
            return base;
        }
        let name = type_name.unwrap_or_else(|| "text".to_owned());
        cast_expr(base, &name)
    }

    #[allow(clippy::too_many_arguments)]
    fn explain(
        &mut self,
        explain_stmt: &rusty_sql::ast::ExplainStmt,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let options = explain_options(explain_stmt)?;
        let plan_start = std::time::Instant::now();
        let plan = self.plan(&explain_stmt.statement, session_id)?;
        let planning_ms = plan_start.elapsed().as_secs_f64() * 1000.0;
        let mut actual_rows: Option<usize> = None;
        let mut execution_ms: Option<f64> = None;
        if options.analyze {
            let exec_start = std::time::Instant::now();
            match explain_stmt.statement.as_ref() {
                Statement::Select(_) => {
                    let (batches, _) = self.execute_plan(
                        &plan,
                        params,
                        snapshot,
                        xid,
                        CommandId::FIRST,
                        batch_size,
                        None,
                        session_id,
                        user,
                    )?;
                    actual_rows = Some(batch_rows(&batches).len());
                }
                Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
                | Statement::Merge(_) => {
                    let result = self.modify(
                        &explain_stmt.statement,
                        params,
                        snapshot,
                        xid,
                        command_id,
                        batch_size,
                        session_id,
                        access_method,
                        user,
                        database,
                        command_counter,
                    )?;
                    actual_rows = Some(parse_command_rows(&result.tag));
                }
                _ => {
                    // Best-effort: execute via normal path if possible.
                    let (batches, counts) = self.execute_plan(
                        &plan,
                        params,
                        snapshot,
                        xid,
                        command_id,
                        batch_size,
                        None,
                        session_id,
                        user,
                    )?;
                    let rows = batch_rows(&batches).len();
                    let affected = counts.inserted + counts.updated + counts.deleted;
                    actual_rows = Some(if rows > 0 { rows } else { affected as usize });
                }
            }
            execution_ms = Some(exec_start.elapsed().as_secs_f64() * 1000.0);
        }

        if options.format == "JSON" {
            let actuals = options.analyze.then(|| rusty_planner::explain::ExplainActuals {
                actual_rows: actual_rows.unwrap_or(0),
                execution_ms: execution_ms.unwrap_or(0.0),
                planning_ms,
            });
            let json = rusty_planner::explain::explain_json_with_options(
                &plan,
                options.verbose,
                actuals,
            );
            return Ok(QueryResult::new(
                vec![field_description("QUERY PLAN", oid::OID_TEXT)],
                vec![vec![Datum::Text(json)]],
                "EXPLAIN".to_owned(),
            ));
        }

        let mut text = explain(&plan);
        if options.analyze {
            let rows = actual_rows.unwrap_or(0);
            let ms = execution_ms.unwrap_or(0.0);
            text = annotate_explain_actuals(&text, ms, rows);
            text.push_str(&format!("Planning Time: {planning_ms:.3} ms\n"));
            text.push_str(&format!("Execution Time: {ms:.3} ms\n"));
        }
        // VERBOSE/COSTS/BUFFERS/TIMING/FORMAT TEXT are accepted (minimal handling).
        // VERBOSE currently has no extra output; COSTS are always shown by renderer.
        let _ = (options.verbose, options.costs, options.buffers, options.timing, options.format);

        Ok(QueryResult::new(
            vec![field_description("QUERY PLAN", oid::OID_TEXT)],
            text.lines()
                .map(|line| vec![Datum::Text(line.to_owned())])
                .collect(),
            "EXPLAIN".to_owned(),
        ))
    }

    // -- INSERT / UPDATE / DELETE -------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn modify(
        &mut self,
        statement: &Statement,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        if let Some(outcome) = self.handle_view_dml(
            statement,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            session_id,
            access_method,
            user,
            database,
            command_counter,
        )? {
            return match outcome {
                view_dml::ViewDmlOutcome::Executed(result) => Ok(result),
                view_dml::ViewDmlOutcome::Rewritten(rewritten) => self.modify(
                    &rewritten,
                    params,
                    snapshot,
                    xid,
                    command_id,
                    batch_size,
                    session_id,
                    access_method,
                    user,
                    database,
                    command_counter,
                ),
            };
        }
        self.reject_system_modification(statement)?;
        self.check_identity_insert(statement)?;
        if let Statement::Update(update) = statement {
            self.check_generated_update(update)?;
        }
        let statement = self.normalize_insert(statement)?;
        if let Statement::Insert(insert) = &statement {
            self.check_generated_insert(insert)?;
        }
        let statement = self.rewrite_sequence_statement(&statement, session_id)?;
        if let Statement::Insert(insert) = &statement
            && let Ok(relation) = self.resolve_relation(&insert.table)
            && relation.is_partitioned()
        {
            let relation = relation.clone();
            return self.insert_partitioned(
                insert,
                &relation,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                user,
                database,
                command_counter,
            );
        }
        let plan = self.plan(&statement, session_id)?;
        let (relation_oid, returning) = match &plan {
            Plan::Insert(node) => (node.relation_oid, &node.returning),
            Plan::Update(node) => (node.relation_oid, &node.returning),
            Plan::Delete(node) => (node.relation_oid, &node.returning),
            Plan::Merge(node) => (node.relation_oid, &node.returning),
            _ => {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "modification did not produce a data-modifying plan",
                ));
            }
        };
        if let Ok(relation) = self.catalog.relation_by_oid(relation_oid)
            && relation.is_system()
        {
            return Err(DbError::new(
                "42501",
                format!("permission denied for table {}", relation.name),
            ));
        }
        let trigger_event = match &plan {
            Plan::Insert(_) => Some("INSERT"),
            Plan::Update(_) => Some("UPDATE"),
            Plan::Delete(_) => Some("DELETE"),
            _ => None,
        };
        if trigger_event.is_some_and(|event| self.has_triggers(relation_oid.value(), event)) {
            return self.modify_with_row_triggers(
                &plan,
                params,
                snapshot,
                xid,
                command_id,
                batch_size,
                session_id,
                access_method,
                user,
                database,
                command_counter,
            );
        }
        let (batches, counts) = self.execute_plan(
            &plan,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            Some(relation_oid),
            session_id,
            user,
        )?;
        let tag = match &plan {
            Plan::Insert(_) => format!("INSERT 0 {}", counts.inserted),
            Plan::Update(_) => format!("UPDATE {}", counts.updated),
            Plan::Delete(_) => format!("DELETE {}", counts.deleted),
            Plan::Merge(_) => format!("MERGE {}", counts.inserted + counts.updated + counts.deleted),
            _ => String::new(),
        };
        Ok(QueryResult::new(
            returning_fields(returning),
            batch_rows(&batches),
            tag,
        ))
    }

    /// Returns whether a relation has an enabled trigger for `event`.
    fn has_triggers(&self, relation_oid: u32, event: &str) -> bool {
        self.ddl.triggers.values().any(|trigger| {
            trigger.relation == relation_oid
                && trigger.enabled
                && trigger_matches_event(&trigger.events, event)
                && (trigger.timing.eq_ignore_ascii_case("BEFORE")
                    || trigger.timing.eq_ignore_ascii_case("AFTER"))
        })
    }

    /// Returns the row triggers of `relation_oid` firing at `timing` for
    /// `event`, ordered by trigger name.
    fn matching_row_triggers(
        &self,
        relation_oid: u32,
        timing: &str,
        event: &str,
    ) -> Vec<TriggerMeta> {
        let mut triggers: Vec<TriggerMeta> = self
            .ddl
            .triggers
            .values()
            .filter(|trigger| {
                trigger.relation == relation_oid
                    && trigger.enabled
                    && trigger.for_each_row
                    && trigger.timing.eq_ignore_ascii_case(timing)
                    && trigger_matches_event(&trigger.events, event)
            })
            .cloned()
            .collect();
        triggers.sort_by(|left, right| left.name.cmp(&right.name));
        triggers
    }

    /// Returns the statement triggers of `relation_oid` firing at `timing` for
    /// `event`, ordered by trigger name.
    fn matching_statement_triggers(
        &self,
        relation_oid: u32,
        timing: &str,
        event: &str,
    ) -> Vec<TriggerMeta> {
        let mut triggers: Vec<TriggerMeta> = self
            .ddl
            .triggers
            .values()
            .filter(|trigger| {
                trigger.relation == relation_oid
                    && trigger.enabled
                    && !trigger.for_each_row
                    && trigger.timing.eq_ignore_ascii_case(timing)
                    && trigger_matches_event(&trigger.events, event)
            })
            .cloned()
            .collect();
        triggers.sort_by(|left, right| left.name.cmp(&right.name));
        triggers
    }

    /// Executes one DML statement when row-level triggers are attached to its
    /// target relation.
    #[allow(clippy::too_many_arguments)]
    fn modify_with_row_triggers(
        &mut self,
        plan: &Plan,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let (relation_oid, returning, event, op) = match plan {
            Plan::Insert(node) => (node.relation_oid, &node.returning, "INSERT", TriggerOp::Insert),
            Plan::Update(node) => (node.relation_oid, &node.returning, "UPDATE", TriggerOp::Update),
            Plan::Delete(node) => (node.relation_oid, &node.returning, "DELETE", TriggerOp::Delete),
            _ => {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "modification did not produce a data-modifying plan",
                ));
            }
        };
        let relation = self
            .catalog
            .relation_by_oid(relation_oid)
            .map_err(catalog_error)?
            .clone();
        let names: Vec<String> = relation
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let table_schema = self
            .catalog
            .namespace_by_oid(relation.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        let before_statement_triggers =
            self.matching_statement_triggers(relation_oid.value(), "BEFORE", event);
        let after_statement_triggers =
            self.matching_statement_triggers(relation_oid.value(), "AFTER", event);
        self.fire_statement_triggers(
            &relation,
            &table_schema,
            &before_statement_triggers,
            TriggerWhen::Before,
            op,
            xid,
            batch_size,
            access_method,
            session_id,
            user,
            database,
            command_counter,
        )?;
        let capture = Rc::new(RefCell::new(CaptureLog::default()));
        self.execute_plan_impl(
            plan,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            Some(relation_oid),
            session_id,
            user,
            Some(Rc::clone(&capture)),
        )?;
        let captured = std::mem::take(&mut capture.borrow_mut().ops);
        let before_triggers = self.matching_row_triggers(relation_oid.value(), "BEFORE", event);
        let after_triggers = self.matching_row_triggers(relation_oid.value(), "AFTER", event);
        let mut actions = Vec::new();
        for operation in captured {
            match operation {
                CapturedOp::Insert { row } => {
                    let Some(new_row) = self.fire_row_triggers(
                        &relation,
                        &names,
                        &table_schema,
                        &before_triggers,
                        TriggerWhen::Before,
                        op,
                        None,
                        Some(&row),
                        xid,
                        batch_size,
                        access_method,
                        session_id,
                        user,
                        database,
                        command_counter,
                    )?
                    else {
                        continue;
                    };
                    actions.push(AppliedRow::Insert(new_row));
                }
                CapturedOp::Update { tid, old, new } => {
                    let Some(new_row) = self.fire_row_triggers(
                        &relation,
                        &names,
                        &table_schema,
                        &before_triggers,
                        TriggerWhen::Before,
                        op,
                        Some(&old),
                        Some(&new),
                        xid,
                        batch_size,
                        access_method,
                        session_id,
                        user,
                        database,
                        command_counter,
                    )?
                    else {
                        continue;
                    };
                    actions.push(AppliedRow::Update {
                        tid,
                        old,
                        new: new_row,
                    });
                }
                CapturedOp::Delete { tid, old } => {
                    let outcome = self.fire_row_triggers(
                        &relation,
                        &names,
                        &table_schema,
                        &before_triggers,
                        TriggerWhen::Before,
                        op,
                        Some(&old),
                        None,
                        xid,
                        batch_size,
                        access_method,
                        session_id,
                        user,
                        database,
                        command_counter,
                    )?;
                    if outcome.is_none() {
                        continue;
                    }
                    actions.push(AppliedRow::Delete { tid, old });
                }
            }
        }
        let (stored_rows, counts) = self.apply_trigger_actions(
            relation_oid,
            &actions,
            snapshot,
            xid,
            command_id,
            session_id,
            user,
        )?;
        if !after_triggers.is_empty() {
            for (action, stored) in actions.iter().zip(stored_rows.iter()) {
                let (old, new) = match action {
                    AppliedRow::Insert(_) => (None, Some(stored.as_slice())),
                    AppliedRow::Update { old, .. } => {
                        (Some(old.as_slice()), Some(stored.as_slice()))
                    }
                    AppliedRow::Delete { old, .. } => (Some(old.as_slice()), None),
                };
                self.fire_row_triggers(
                    &relation,
                    &names,
                    &table_schema,
                    &after_triggers,
                    TriggerWhen::After,
                    op,
                    old,
                    new,
                    xid,
                    batch_size,
                    access_method,
                    session_id,
                    user,
                    database,
                    command_counter,
                )?;
            }
        }
        self.fire_statement_triggers(
            &relation,
            &table_schema,
            &after_statement_triggers,
            TriggerWhen::After,
            op,
            xid,
            batch_size,
            access_method,
            session_id,
            user,
            database,
            command_counter,
        )?;
        let mut rows = Vec::new();
        if !returning.is_empty() {
            for (action, stored) in actions.iter().zip(stored_rows.iter()) {
                let values = match action {
                    AppliedRow::Delete { old, .. } => old,
                    _ => stored,
                };
                let mut out = Vec::with_capacity(returning.len());
                for entry in returning {
                    if let rusty_planner::query::Expr::Var(var) = &entry.expr {
                        let value = names
                            .iter()
                            .position(|name| *name == var.name)
                            .and_then(|index| values.get(index).cloned())
                            .unwrap_or(Datum::Null);
                        out.push(value);
                    } else {
                        let expression = rusty_planner::explain::render_expr(&entry.expr);
                        out.push(eval_row_expr(&expression, &names, values)?);
                    }
                }
                rows.push(out);
            }
        }
        let tag = match plan {
            Plan::Insert(_) => format!("INSERT 0 {}", counts.inserted),
            Plan::Update(_) => format!("UPDATE {}", counts.updated),
            Plan::Delete(_) => format!("DELETE {}", counts.deleted),
            _ => String::new(),
        };
        Ok(QueryResult::new(returning_fields(returning), rows, tag))
    }

    /// Runs all statement-level triggers of one timing once for a statement.
    #[allow(clippy::too_many_arguments)]
    fn fire_statement_triggers(
        &mut self,
        relation: &Relation,
        table_schema: &str,
        triggers: &[TriggerMeta],
        when: TriggerWhen,
        op: TriggerOp,
        xid: TransactionId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<(), DbError> {
        if triggers.is_empty() {
            return Ok(());
        }
        if self.trigger_depth >= MAX_TRIGGER_DEPTH {
            return Err(DbError::new("54001", "too many trigger levels"));
        }
        self.trigger_depth += 1;
        let result = (|| -> Result<(), DbError> {
            for trigger in triggers {
                if let Some(condition) = &trigger.when {
                    let value = eval_trigger_when(condition, &[], None, None)?;
                    if !matches!(value, Datum::Bool(true)) {
                        continue;
                    }
                }
                let Some(meta) = self.ddl.functions.get(&trigger.function_oid).cloned() else {
                    if let Some(name) = crate::builtin_triggers::name_for_oid(trigger.function_oid) {
                        return Err(DbError::new(
                            "39P01",
                            format!("{name} must be fired FOR EACH ROW"),
                        ));
                    }
                    return Err(DbError::new(
                        "42883",
                        format!("function for trigger \"{}\" does not exist", trigger.name),
                    ));
                };
                let mut context = TriggerContext::new(
                    trigger.name.clone(),
                    when,
                    TriggerLevel::Statement,
                    op,
                    relation.oid.value(),
                    relation.name.clone(),
                    table_schema.to_owned(),
                );
                if !trigger.args.is_empty() {
                    context = context.with_argv(trigger.args.clone());
                }
                self.invoke_trigger(
                    &meta,
                    &context,
                    xid,
                    batch_size,
                    access_method,
                    session_id,
                    user,
                    database,
                    command_counter,
                )?;
            }
            Ok(())
        })();
        self.trigger_depth -= 1;
        result
    }

    /// Runs all triggers of one row-level timing against one row.
    ///
    /// Returns the possibly modified `NEW` row, or `None` when a BEFORE
    /// trigger returned `NULL` and the row must be skipped.
    #[allow(clippy::too_many_arguments)]
    fn fire_row_triggers(
        &mut self,
        relation: &Relation,
        names: &[String],
        table_schema: &str,
        triggers: &[TriggerMeta],
        when: TriggerWhen,
        op: TriggerOp,
        old: Option<&[Datum]>,
        new: Option<&[Datum]>,
        xid: TransactionId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<Option<Vec<Datum>>, DbError> {
        if triggers.is_empty() {
            return Ok(new.map(<[Datum]>::to_vec));
        }
        if self.trigger_depth >= MAX_TRIGGER_DEPTH {
            return Err(DbError::new("54001", "too many trigger levels"));
        }
        self.trigger_depth += 1;
        let column_types: Vec<u32> = relation
            .visible_attributes()
            .map(|attribute| attribute.type_oid.value())
            .collect();
        let mut current_new = new.map(<[Datum]>::to_vec);
        let result = (|| -> Result<Option<Vec<Datum>>, DbError> {
            for trigger in triggers {
                if let Some(condition) = &trigger.when {
                    let value = eval_trigger_when(
                        condition,
                        names,
                        old,
                        current_new.as_deref(),
                    )?;
                    if !matches!(value, Datum::Bool(true)) {
                        continue;
                    }
                }
                let meta = self.ddl.functions.get(&trigger.function_oid).cloned();
                if meta.is_none()
                    && crate::builtin_triggers::name_for_oid(trigger.function_oid).is_none()
                {
                    return Err(DbError::new(
                        "42883",
                        format!("function for trigger \"{}\" does not exist", trigger.name),
                    ));
                }
                let mut context = TriggerContext::new(
                    trigger.name.clone(),
                    when,
                    TriggerLevel::Row,
                    op,
                    relation.oid.value(),
                    relation.name.clone(),
                    table_schema.to_owned(),
                );
                if !trigger.args.is_empty() {
                    context = context.with_argv(trigger.args.clone());
                }
                if let Some(values) = old {
                    context = context.with_old(trigger_row_fields(names, values));
                }
                if let Some(values) = current_new.as_deref() {
                    context = context.with_new(trigger_row_fields(names, values));
                }
                let outcome = if let Some(meta) = &meta {
                    self.invoke_trigger(
                        meta,
                        &context,
                        xid,
                        batch_size,
                        access_method,
                        session_id,
                        user,
                        database,
                        command_counter,
                    )?
                } else {
                    let name = crate::builtin_triggers::name_for_oid(trigger.function_oid)
                        .unwrap_or_default();
                    crate::builtin_triggers::invoke(name, &context)?
                };
                if when == TriggerWhen::Before {
                    match outcome.row {
                        None => return Ok(None),
                        Some(fields) => {
                            let fallback = current_new.as_deref().unwrap_or(&[]);
                            let mut updated = apply_trigger_fields(names, &fields, fallback);
                            for (value, column_type) in updated.iter_mut().zip(column_types.iter()) {
                                if !value.is_null()
                                    && *column_type != oid::OID_INVALID
                                    && value.type_oid() != *column_type
                                {
                                    *value = cast(value, *column_type)
                                        .map_err(|error| exec_error(ExecError::Function(error)))?;
                                }
                            }
                            current_new = Some(updated);
                        }
                    }
                }
            }
            Ok(current_new)
        })();
        self.trigger_depth -= 1;
        result
    }

    /// Compiles and invokes one trigger function.
    #[allow(clippy::too_many_arguments)]
    fn invoke_trigger(
        &mut self,
        meta: &FunctionMeta,
        context: &TriggerContext,
        xid: TransactionId,
        batch_size: usize,
        access_method: &str,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<TriggerResult, DbError> {
        let body = meta.body.as_deref().unwrap_or(&meta.entry.source);
        if !meta.language.eq_ignore_ascii_case("plpgsql") {
            return Err(DbError::feature_not_supported(&format!(
                "trigger functions in language \"{}\"",
                meta.language
            )));
        }
        let mut function = PlpgsqlFunction::compile_trigger(body).map_err(plpgsql_to_db)?;
        let mut spi = EngineSpi {
            inner: self,
            xid,
            command_counter,
            batch_size: batch_size.max(1),
            access_method: access_method.to_owned(),
            session_id,
            user: user.to_owned(),
            database: database.to_owned(),
        };
        function
            .call_trigger(context, &mut spi)
            .map_err(plpgsql_to_db)
    }

    /// Applies the row modifications selected after BEFORE triggers and
    /// returns the stored rows in the same order.
    #[allow(clippy::too_many_arguments)]
    fn apply_trigger_actions(
        &mut self,
        relation_oid: Oid,
        actions: &[AppliedRow],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        backend_pid: i32,
        user: &str,
    ) -> Result<(Vec<Vec<Datum>>, Counts), DbError> {
        if actions.is_empty() {
            return Ok((Vec::new(), Counts::default()));
        }
        let method = self.relation_method(relation_oid)?;
        let mut heap = self.take_heap_store(
            snapshot,
            xid,
            command_id,
            Some(relation_oid),
            backend_pid,
            user,
        );
        let mut stored_rows = Vec::with_capacity(actions.len());
        let mut failure: Option<DbError> = None;
        for action in actions {
            if failure.is_some() {
                break;
            }
            match action {
                AppliedRow::Insert(row) => {
                    match heap.apply_insert_row(relation_oid, method, row) {
                        Ok(stored) => {
                            heap.inserted += 1;
                            stored_rows.push(stored);
                        }
                        Err(error) => failure = Some(error),
                    }
                }
                AppliedRow::Update { tid, old, new } => {
                    match heap.apply_update_at(relation_oid, method, *tid, old, new.clone()) {
                        Ok(stored) => {
                            heap.updated += 1;
                            stored_rows.push(stored);
                        }
                        Err(error) => failure = Some(error),
                    }
                }
                AppliedRow::Delete { tid, old } => {
                    match heap.apply_delete_at(relation_oid, method, *tid, old) {
                        Ok(()) => {
                            heap.deleted += 1;
                            stored_rows.push(old.clone());
                        }
                        Err(error) => failure = Some(error),
                    }
                }
            }
        }
        let counts = Counts {
            inserted: heap.inserted,
            updated: heap.updated,
            deleted: heap.deleted,
        };
        self.relations = heap.relations;
        self.indexes = heap.indexes;
        self.clog = heap.clog;
        for oid in heap.dirty {
            if let Some(TableStorage::Columnar(table)) = self.relations.get_mut(&oid) {
                table.flush().map_err(columnar_error)?;
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok((stored_rows, counts))
    }

    fn information_schema_rows(&self) -> BTreeMap<u32, Vec<Vec<Datum>>> {
        let mut out = BTreeMap::new();
        let db_name = self
            .catalog
            .databases()
            .next()
            .map(|db| db.name.clone())
            .unwrap_or_else(|| "postgres".to_owned());

        // schemata
        let mut schemata_rows = Vec::new();
        let mut namespaces: Vec<_> = self.catalog.namespaces().cloned().collect();
        namespaces.sort_by(|a, b| a.name.cmp(&b.name));
        for ns in &namespaces {
            let owner = self
                .catalog
                .role_by_oid(ns.owner)
                .map(|role| role.name.clone())
                .unwrap_or_else(|_| ns.owner.value().to_string());
            schemata_rows.push(vec![
                Datum::Text(db_name.clone()),
                Datum::Text(ns.name.clone()),
                Datum::Text(owner),
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
            ]);
        }
        out.insert(INFO_SCHEMA_SCHEMATA_OID.value(), schemata_rows);

        // tables / views / columns
        let mut table_rows = Vec::new();
        let mut view_rows = Vec::new();
        let mut column_rows = Vec::new();

        let mut relations: Vec<_> = self.catalog.relations().cloned().collect();
        relations.sort_by(|a, b| {
            let na = self
                .catalog
                .namespace_by_oid(a.namespace)
                .map(|n| n.name.as_str())
                .unwrap_or("");
            let nb = self
                .catalog
                .namespace_by_oid(b.namespace)
                .map(|n| n.name.as_str())
                .unwrap_or("");
            (na, &a.name).cmp(&(nb, &b.name))
        });

        for relation in &relations {
            let Some(ns) = self.catalog.namespace_by_oid(relation.namespace).ok() else {
                continue;
            };
            let schema_name = ns.name.clone();
            // Skip internal toast schemas/tables from information_schema output.
            if schema_name == "pg_toast" || schema_name.starts_with("pg_toast_") {
                continue;
            }
            let table_type = match relation.relkind {
                RelKind::Table | RelKind::PartitionedTable => Some("BASE TABLE"),
                RelKind::View => Some("VIEW"),
                RelKind::ForeignTable => Some("FOREIGN TABLE"),
                // materialized views and others: expose minimally when meaningful
                RelKind::MaterializedView => Some("VIEW"),
                _ => None,
            };
            let Some(table_type) = table_type else {
                continue;
            };

            table_rows.push(vec![
                Datum::Text(db_name.clone()),
                Datum::Text(schema_name.clone()),
                Datum::Text(relation.name.clone()),
                Datum::Text(table_type.to_owned()),
            ]);

            if relation.relkind == RelKind::View {
                let def = self
                    .ddl
                    .views
                    .get(&relation.oid.value())
                    .map(|view| view.query.clone())
                    .unwrap_or_default();
                view_rows.push(vec![
                    Datum::Text(db_name.clone()),
                    Datum::Text(schema_name.clone()),
                    Datum::Text(relation.name.clone()),
                    Datum::Text(def),
                ]);
            }

            for (idx, attr) in relation.visible_attributes().enumerate() {
                let type_name = self
                    .catalog
                    .type_by_oid(attr.type_oid)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|_| format!("oid_{}", attr.type_oid.value()));
                let is_nullable = if attr.not_null { "NO" } else { "YES" };
                let default = attr
                    .default_expr
                    .clone()
                    .map(Datum::Text)
                    .unwrap_or(Datum::Null);
                column_rows.push(vec![
                    Datum::Text(db_name.clone()),
                    Datum::Text(schema_name.clone()),
                    Datum::Text(relation.name.clone()),
                    Datum::Text(attr.name.clone()),
                    Datum::Int4((idx as i32) + 1),
                    default,
                    Datum::Text(is_nullable.to_owned()),
                    Datum::Text(type_name),
                ]);
            }
        }

        out.insert(INFO_SCHEMA_TABLES_OID.value(), table_rows);
        out.insert(INFO_SCHEMA_VIEWS_OID.value(), view_rows);
        out.insert(INFO_SCHEMA_COLUMNS_OID.value(), column_rows);
        out
    }

    // -- plan execution -----------------------------------------------------

    fn execute_plan(
        &mut self,
        plan: &Plan,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        sink_oid: Option<Oid>,
        backend_pid: i32,
        user: &str,
    ) -> Result<(Vec<Batch>, Counts), DbError> {
        self.execute_plan_impl(
            plan, params, snapshot, xid, command_id, batch_size, sink_oid, backend_pid, user,
            None,
        )
    }

    /// Builds the row-level security state of every relation the current
    /// user cannot bypass, using the policies that apply to the user's roles.
    fn build_rls_metadata(&self, user: &str) -> BTreeMap<u32, RlsRelation> {
        let mut out = BTreeMap::new();
        let role = self.catalog.role(user).ok();
        if role.is_some_and(|entry| entry.superuser || entry.bypass_rls)
            || (role.is_none() && user.eq_ignore_ascii_case("postgres"))
        {
            return out;
        }
        let current_oid = role.map(|entry| entry.oid).unwrap_or(Oid::INVALID);
        let effective_roles = if current_oid == Oid::INVALID {
            BTreeSet::new()
        } else {
            self.catalog.effective_roles(current_oid)
        };
        let mut role_names: BTreeSet<String> = effective_roles
            .iter()
            .filter_map(|oid| {
                self.catalog
                    .role_by_oid(*oid)
                    .ok()
                    .map(|entry| entry.name.clone())
            })
            .collect();
        role_names.insert(user.to_owned());
        for relation in self.catalog.relations() {
            if !relation.row_security || relation.is_system() {
                continue;
            }
            if relation.owner == current_oid && !relation.force_row_security {
                continue;
            }
            let policies = self
                .ddl
                .policies
                .values()
                .filter(|policy| {
                    policy.relation == relation.oid.value()
                        && policy_applies_to_roles(policy, &role_names)
                })
                .cloned()
                .collect();
            out.insert(
                relation.oid.value(),
                RlsRelation {
                    name: relation.name.clone(),
                    columns: relation
                        .visible_attributes()
                        .map(|attribute| attribute.name.clone())
                        .collect(),
                    policies,
                    current_user: user.to_owned(),
                },
            );
        }
        out
    }

    /// Moves the engine's live storage into a [`HeapStore`] for executor use.
    fn take_heap_store(
        &mut self,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        sink_oid: Option<Oid>,
        backend_pid: i32,
        user: &str,
    ) -> HeapStore {
        let sequence_rows: BTreeMap<u32, Vec<Vec<Datum>>> = self
            .ddl
            .sequences
            .values()
            .map(|sequence| {
                (
                    sequence.oid,
                    vec![vec![
                        Datum::Int8(sequence.last_value),
                        Datum::Int8(0),
                        Datum::Bool(sequence.is_called),
                    ]],
                )
            })
            .collect();
        let mut virtual_rows = self.information_schema_rows();
        virtual_rows.extend(crate::system_views::rows(
            &self.catalog,
            &self.ddl,
            &self.transactions.prepared,
        ));
        let check_constraints = self.collect_check_constraints();
        let domain_constraints = self.collect_domain_constraints();
        let generated_columns = self.collect_generated_columns();
        let relation_runtime = self.collect_relation_runtime();
        let foreign_keys = self.collect_foreign_keys(&relation_runtime);
        let rls = self.build_rls_metadata(user);
        let relations = std::mem::take(&mut self.relations);
        let indexes = std::mem::take(&mut self.indexes);
        let clog = std::mem::replace(&mut self.clog, Clog::in_memory());
        HeapStore {
            data_dir: self.data_dir.clone(),
            stats: std::sync::Arc::clone(&self.stats),
            backend_pid,
            relations,
            indexes,
            check_constraints,
            domain_constraints,
            generated_columns,
            relation_runtime,
            rls,
            foreign_keys,
            sequence_rows,
            virtual_rows,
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
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_plan_impl(
        &mut self,
        plan: &Plan,
        params: &[rusty_types::Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        sink_oid: Option<Oid>,
        backend_pid: i32,
        user: &str,
        capture: Option<Rc<RefCell<CaptureLog>>>,
    ) -> Result<(Vec<Batch>, Counts), DbError> {
        let store = Rc::new(RefCell::new(self.take_heap_store(
            snapshot,
            xid,
            command_id,
            sink_oid,
            backend_pid,
            user,
        )));
        let plan = rewrite_index_only(plan.clone());
        let runtime = Arc::new(Mutex::new(SequenceRuntime {
            sequences: self.ddl.sequences.clone(),
            names: self
                .catalog
                .relations()
                .filter(|relation| relation.relkind == RelKind::Sequence)
                .map(|relation| (relation.oid.value(), relation.name.clone()))
                .collect(),
            sessions: self.sequence_sessions.clone(),
            session_id: backend_pid,
            dirty: false,
        }));
        let provider_runtime = Arc::clone(&runtime);
        let provider: rusty_funcs::SequenceProvider = Arc::new(move |name, args| {
            provider_runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .call(name, args)
        });
        rusty_funcs::set_sequence_provider(Some(provider));
        let result = run_executor(
            &self.catalog,
            &plan,
            Rc::clone(&store),
            batch_size,
            sink_oid,
            params,
            capture,
        );
        rusty_funcs::set_sequence_provider(None);
        let (sequences, sessions, dirty) = {
            let guard = runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.sequences.clone(),
                guard.sessions.clone(),
                guard.dirty,
            )
        };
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
        self.indexes = heap.indexes;
        self.clog = heap.clog;
        if dirty {
            self.ddl.sequences = sequences;
            self.sequence_sessions = sessions;
            self.persist_ddl()?;
        } else {
            self.sequence_sessions = sessions;
        }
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

    fn locate_copy_row(
        &mut self,
        oid: Oid,
        row: &[Datum],
        xid: TransactionId,
        command_id: CommandId,
        consumed: &mut BTreeSet<RowId>,
    ) -> Result<RowId, DbError> {
        {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                oid,
                AccessMethod::Columnar,
            )?;
            let TableStorage::Columnar(table) = table else {
                return Err(wrong_storage());
            };
            table.flush().map_err(columnar_error)?;
        }
        let mut snapshot = self.snapshot(command_id);
        snapshot.set_curcid(CommandId::from_u32(command_id.as_u32().saturating_add(1)));
        let candidates: Vec<(Vec<Datum>, RowId)> = {
            let table = ensure_storage(
                &mut self.relations,
                &self.data_dir,
                oid,
                AccessMethod::Columnar,
            )?;
            let TableStorage::Columnar(table) = table else {
                return Err(wrong_storage());
            };
            let request = ScanRequest::all(table.column_count());
            let context = MvccScan::new(&snapshot, &self.clog, xid);
            let mut scan = table
                .scan_mvcc(&request, &context)
                .map_err(columnar_error)?;
            let mut rows = Vec::new();
            while let Some(batch) = scan.next_batch().map_err(columnar_error)? {
                rows.extend(batch.rows.into_iter().zip(batch.row_ids));
            }
            rows
        };
        let found = candidates
            .into_iter()
            .find(|(candidate, id)| candidate == row && !consumed.contains(id))
            .map(|(_, id)| id);
        match found {
            Some(id) => {
                consumed.insert(id);
                Ok(id)
            }
            None => Err(missing_row()),
        }
    }

    fn check_row_domain_constraints(
        &self,
        relation: Oid,
        values: &[Datum],
    ) -> Result<(), DbError> {
        let entry = self
            .catalog
            .relation_by_oid(relation)
            .map_err(catalog_error)?;
        let mut constraints = Vec::new();
        for (position, attribute) in entry.visible_attributes().enumerate() {
            let Some(&declared) = self
                .ddl
                .declared_types
                .get(&(entry.oid.value(), attribute.attnum))
            else {
                continue;
            };
            let mut current = declared;
            for _ in 0..32 {
                let Some(meta) = self.ddl.types.get(&current) else {
                    break;
                };
                if meta.kind != UserTypeKind::Domain {
                    break;
                }
                if meta.not_null {
                    constraints.push(DomainConstraint {
                        column: position,
                        domain_name: meta.name.clone(),
                        check_name: None,
                        expression: String::new(),
                    });
                }
                for check in &meta.checks {
                    constraints.push(DomainConstraint {
                        column: position,
                        domain_name: meta.name.clone(),
                        check_name: Some(check.name.clone()),
                        expression: check.expr.clone(),
                    });
                }
                if meta.base_type == 0 || meta.base_type == current {
                    break;
                }
                current = meta.base_type;
            }
        }
        for constraint in &constraints {
            constraint.validate(values)?;
        }
        Ok(())
    }

    fn check_row_check_constraints(
        &self,
        relation: Oid,
        values: &[Datum],
    ) -> Result<(), DbError> {
        let entry = self
            .catalog
            .relation_by_oid(relation)
            .map_err(catalog_error)?;
        let columns: Vec<String> = entry
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        for constraint in self.catalog.constraints_on(relation) {
            if constraint.kind != rusty_catalog::ConstraintKind::Check {
                continue;
            }
            let Some(expression) = &constraint.expression else {
                continue;
            };
            if !evaluate_check_expression(expression, &columns, values, &constraint.name)? {
                return Err(DbError::new(
                    "23514",
                    format!(
                        "new row for relation \"{}\" violates check constraint \"{}\"",
                        entry.name, constraint.name
                    ),
                ));
            }
        }
        Ok(())
    }

    fn check_unique_direct(
        &self,
        relation: Oid,
        values: &[Datum],
        exclude: Option<u64>,
    ) -> Result<(), DbError> {
        for index in self.indexes.values() {
            if index.entry.relation != relation || !index.entry.unique {
                continue;
            }
            if !index_row_matches(index, values)? {
                continue;
            }
            let key = index_key(index, values)?;
            for row in &index.rows {
                if Some(row.tid) == exclude {
                    continue;
                }
                if row.key == key && self.clog.get_status(row.xmin) != TransactionStatus::Aborted {
                    return Err(unique_violation(&index.entry.name));
                }
            }
        }
        Ok(())
    }

    fn index_add_direct(
        &mut self,
        relation: Oid,
        values: &[Datum],
        tid: u64,
        xmin: TransactionId,
    ) -> Result<(), DbError> {
        for index in self.indexes.values_mut() {
            if index.entry.relation == relation {
                if !index_row_matches(index, values)? {
                    continue;
                }
                let key = index_key(index, values)?;
                index.insert(key, tid, xmin)?;
            }
        }
        Ok(())
    }

    fn copy_columns(&self, statement: &CopyStmt, session_id: i32) -> Result<usize, DbError> {
        if let Some(query) = &statement.query {
            let plan = self.plan(&Statement::Select((**query).clone()), session_id)?;
            return Ok(plan.schema().len());
        }
        if statement.table.is_none() {
            return Err(DbError::feature_not_supported("COPY of a statement"));
        }
        let (_, columns, _) = self.copy_shape(statement)?;
        Ok(columns.len())
    }

    fn reindex_context(
        &mut self,
        mut context: TxnContext,
        target: Option<&str>,
    ) -> (TxnContext, Result<QueryResult, DbError>) {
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
        let result = self.reindex(target, &snapshot, xid);
        self.end_statement(&mut context, implicit, result.is_ok());
        (context, result)
    }

    fn copy_from_context(
        &mut self,
        mut context: TxnContext,
        statement: &CopyStmt,
        data: &[u8],
    ) -> (TxnContext, Result<u64, DbError>) {
        if let Err(error) =
            self.check_table_privileges(&Statement::Copy(statement.clone()), &context.user)
        {
            if !context.explicit {
                context.clear();
            }
            return (context, Err(error));
        }
        let (implicit, command_id, snapshot) = match self.begin_statement(&mut context, true) {
            Ok(prepared) => prepared,
            Err(error) => {
                if !context.explicit {
                    context.clear();
                }
                return (context, Err(error));
            }
        };
        let xid = context.xid.unwrap_or(TransactionId::INVALID);
        let session_id = context.backend_pid;
        let user = context.user.clone();
        let database = context.database.clone();
        let result = self.copy_rows_in(
            statement,
            data,
            &snapshot,
            xid,
            command_id,
            session_id,
            &user,
            &database,
            &mut context.command_id,
        );
        self.end_statement(&mut context, implicit, result.is_ok());
        (context, result)
    }

    fn copy_to_context(
        &mut self,
        mut context: TxnContext,
        statement: &CopyStmt,
    ) -> (TxnContext, Result<(Vec<u8>, u64), DbError>) {
        if let Err(error) =
            self.check_table_privileges(&Statement::Copy(statement.clone()), &context.user)
        {
            if !context.explicit {
                context.clear();
            }
            return (context, Err(error));
        }
        let (implicit, command_id, snapshot) = match self.begin_statement(&mut context, false) {
            Ok(prepared) => prepared,
            Err(error) => {
                if !context.explicit {
                    context.clear();
                }
                return (context, Err(error));
            }
        };
        let xid = context.xid.unwrap_or(TransactionId::INVALID);
        let result = self.copy_rows_out(
            statement,
            &snapshot,
            xid,
            command_id,
            context.backend_pid,
            &context.user,
        );
        self.end_statement(&mut context, implicit, result.is_ok());
        (context, result)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_rows_in(
        &mut self,
        statement: &CopyStmt,
        data: &[u8],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        session_id: i32,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<u64, DbError> {
        let options = copy_options(statement)?;
        let (relation_oid, columns, visible_count) = self.copy_shape(statement)?;
        let method = self.relation_method(relation_oid)?;
        let access_method = match method {
            AccessMethod::Heap => "heap",
            AccessMethod::Columnar => "rustycolumnar",
        };
        let batch_size = 1024usize;
        let relation = self
            .catalog
            .relation_by_oid(relation_oid)
            .map_err(catalog_error)?
            .clone();
        let names: Vec<String> = relation
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let table_schema = self
            .catalog
            .namespace_by_oid(relation.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        let before_row_triggers =
            self.matching_row_triggers(relation_oid.value(), "BEFORE", "INSERT");
        let after_row_triggers =
            self.matching_row_triggers(relation_oid.value(), "AFTER", "INSERT");
        let before_statement_triggers =
            self.matching_statement_triggers(relation_oid.value(), "BEFORE", "INSERT");
        let after_statement_triggers =
            self.matching_statement_triggers(relation_oid.value(), "AFTER", "INSERT");
        self.fire_statement_triggers(
            &relation,
            &table_schema,
            &before_statement_triggers,
            TriggerWhen::Before,
            TriggerOp::Insert,
            xid,
            batch_size,
            access_method,
            session_id,
            user,
            database,
            command_counter,
        )?;
        let rls = self.build_rls_metadata(user);
        let relation_runtime = self.collect_relation_runtime();
        let foreign_keys = self.collect_foreign_keys(&relation_runtime);
        let mut own_snapshot = snapshot.clone();
        own_snapshot.set_curcid(CommandId::from_u32(
            command_id.as_u32().saturating_add(1),
        ));
        let mut inserted = 0u64;
        let mut copy_row_ids = BTreeSet::new();
        let rows: Vec<Vec<Datum>> = if options.format == CopyFormatKind::Binary {
            parse_binary_records(data, columns.len())?
                .into_iter()
                .map(|record| {
                    let mut full = vec![Datum::Null; visible_count];
                    for (value, (position, type_oid, _)) in record.into_iter().zip(&columns) {
                        full[*position] = if let Some(bytes) = value {
                            TypeIo::from_binary(*type_oid, &bytes)
                                .map_err(|e| DbError::new(e.sqlstate(), e.message()))?
                        } else {
                            Datum::Null
                        };
                    }
                    Ok(full)
                })
                .collect::<Result<_, DbError>>()?
        } else {
            let text = std::str::from_utf8(data)
                .map_err(|_| DbError::new("22021", "COPY data is not valid UTF-8"))?;
            parse_copy_records(text, options, columns.len())?
                .into_iter()
                .map(|record| {
                    let mut full = vec![Datum::Null; visible_count];
                    for (value, (position, type_oid, _)) in record.into_iter().zip(&columns) {
                        full[*position] = text_to_datum(value, *type_oid)?;
                    }
                    Ok(full)
                })
                .collect::<Result<_, DbError>>()?
        };
        for mut full in rows {
            self.compute_generated_columns_row(&relation, &mut full)?;
            if !before_row_triggers.is_empty() {
                let Some(modified) = self.fire_row_triggers(
                    &relation,
                    &names,
                    &table_schema,
                    &before_row_triggers,
                    TriggerWhen::Before,
                    TriggerOp::Insert,
                    None,
                    Some(&full),
                    xid,
                    batch_size,
                    access_method,
                    session_id,
                    user,
                    database,
                    command_counter,
                )?
                else {
                    continue;
                };
                full = modified;
                self.compute_generated_columns_row(&relation, &mut full)?;
            }
            check_rls_with_check_row(&rls, relation_oid, &full, RlsCommand::Insert)?;
            self.check_row_check_constraints(relation_oid, &full)?;
            self.check_row_domain_constraints(relation_oid, &full)?;
            self.check_unique_direct(relation_oid, &full, None)?;
            self.check_copy_row_foreign_keys(
                &foreign_keys,
                relation_oid,
                &full,
                &own_snapshot,
                xid,
            )?;
            let mut raw_tid = {
                let table =
                    ensure_storage(&mut self.relations, &self.data_dir, relation_oid, method)?;
                match table {
                    TableStorage::Heap(table) => {
                        let tid = table
                            .insert(HeapTupleHeader::new(xid, command_id), &full)
                            .map_err(heap_error)?;
                        encode_heap_tid(tid)
                    }
                    TableStorage::Columnar(table) => {
                        let rows = [full.clone()];
                        table
                            .insert_mvcc(xid, command_id, &rows)
                            .map_err(columnar_error)?;
                        u64::MAX
                    }
                }
            };
            if method == AccessMethod::Columnar {
                raw_tid = encode_row_id(self.locate_copy_row(
                    relation_oid,
                    &full,
                    xid,
                    command_id,
                    &mut copy_row_ids,
                )?);
            }
            self.index_add_direct(relation_oid, &full, raw_tid, xid)?;
            inserted += 1;
            if !after_row_triggers.is_empty() {
                self.fire_row_triggers(
                    &relation,
                    &names,
                    &table_schema,
                    &after_row_triggers,
                    TriggerWhen::After,
                    TriggerOp::Insert,
                    None,
                    Some(&full),
                    xid,
                    batch_size,
                    access_method,
                    session_id,
                    user,
                    database,
                    command_counter,
                )?;
            }
        }
        self.fire_statement_triggers(
            &relation,
            &table_schema,
            &after_statement_triggers,
            TriggerWhen::After,
            TriggerOp::Insert,
            xid,
            batch_size,
            access_method,
            session_id,
            user,
            database,
            command_counter,
        )?;
        Ok(inserted)
    }

    /// Validates one COPY row against the foreign keys of `relation`.
    fn check_copy_row_foreign_keys(
        &mut self,
        foreign_keys: &[ForeignKeyDef],
        relation: Oid,
        row: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<(), DbError> {
        for foreign_key in foreign_keys
            .iter()
            .filter(|foreign_key| foreign_key.child_oid == relation.value())
        {
            let Some(key) = extract_key(row, &foreign_key.child_columns) else {
                continue;
            };
            let mut exists = self.copy_parent_row_exists(foreign_key, &key, snapshot, xid)?;
            if !exists && foreign_key.parent_oid == relation.value() {
                exists = extract_key(row, &foreign_key.parent_columns).as_deref()
                    == Some(key.as_slice());
            }
            if !exists {
                return Err(foreign_key_child_violation(
                    &foreign_key.child_name,
                    &foreign_key.name,
                ));
            }
        }
        Ok(())
    }

    /// Scans `foreign_key`'s parent relation for a matching referenced key.
    fn copy_parent_row_exists(
        &mut self,
        foreign_key: &ForeignKeyDef,
        key: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
    ) -> Result<bool, DbError> {
        let parent_oid = Oid::new(foreign_key.parent_oid);
        let method = self.relation_method(parent_oid)?;
        let rows: Vec<Vec<Datum>> = {
            let table = ensure_storage(&mut self.relations, &self.data_dir, parent_oid, method)?;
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
        Ok(rows
            .iter()
            .any(|row| key_matches(row, &foreign_key.parent_columns, key)))
    }

    fn copy_rows_out(
        &mut self,
        statement: &CopyStmt,
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        session_id: i32,
        user: &str,
    ) -> Result<(Vec<u8>, u64), DbError> {
        let options = copy_options(statement)?;
        let (rows, names, type_oids): (Vec<Vec<Datum>>, Vec<String>, Vec<u32>) =
            if let Some(query) = &statement.query {
                let query_statement = Statement::Select((**query).clone());
                let query =
                    self.rewrite_sequence_statement(&query_statement, session_id)?;
                let plan = self.plan(&query, session_id)?;
                let schema = plan.schema();
                let names: Vec<String> =
                    schema.iter().map(|column| column.name.clone()).collect();
                let type_oids: Vec<u32> =
                    schema.iter().map(|column| column.type_oid).collect();
                let (batches, _) = self.execute_plan(
                    &plan,
                    &[],
                    snapshot,
                    xid,
                    command_id,
                    1024,
                    None,
                    session_id,
                    user,
                )?;
                (batch_rows(&batches), names, type_oids)
            } else if statement.table.is_some() {
                let (relation_oid, columns, _) = self.copy_shape(statement)?;
                let method = self.relation_method(relation_oid)?;
                let stored_rows: Vec<Vec<Datum>> = {
                    let table =
                        ensure_storage(&mut self.relations, &self.data_dir, relation_oid, method)?;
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
                            while let Some(batch) =
                                scan.next_batch().map_err(columnar_error)?
                            {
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
                let type_oids: Vec<u32> =
                    columns.iter().map(|(_, oid, _)| *oid).collect();
                let names: Vec<String> =
                    columns.into_iter().map(|(_, _, name)| name).collect();
                (rows, names, type_oids)
            } else {
                return Err(DbError::feature_not_supported("COPY of a statement"));
            };
        let count = rows.len() as u64;
        if options.format == CopyFormatKind::Binary {
            return Ok((format_binary_records(&rows, &type_oids), count));
        }
        Ok((format_copy_records(&rows, options, &names), count))
    }

    fn copy_shape(&self, statement: &CopyStmt) -> Result<CopyShape, DbError> {
        let table = statement
            .table
            .as_ref()
            .ok_or_else(|| DbError::feature_not_supported("COPY of a query"))?;
        let relation = self.resolve_relation(table)?;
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
        self.refresh_catalog_introspect();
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
            payload.push(u8::from(relation.row_security));
            payload.push(u8::from(relation.force_row_security));
            put_u32(
                &mut payload,
                u32::from_ne_bytes(relation.relpages.to_ne_bytes()),
            );
            put_u32(&mut payload, relation.reltuples.to_bits());
            for attribute in &relation.columns {
                payload.push(b'A');
                put_u32(&mut payload, relation.oid.value());
                payload.extend_from_slice(&attribute.attnum.to_le_bytes());
                put_u32(&mut payload, attribute.type_oid.value());
                payload.push(u8::from(attribute.not_null));
                put_str(&mut payload, &attribute.name);
            }
            if !relation.parents.is_empty()
                || relation.partition_bound.is_some()
                || relation.partition_key.is_some()
            {
                payload.push(b'P');
                put_u32(&mut payload, relation.oid.value());
                put_u32(&mut payload, relation.parents.len() as u32);
                for parent in &relation.parents {
                    put_u32(&mut payload, parent.value());
                }
                match &relation.partition_key {
                    Some(key) => {
                        payload.push(key.strategy as u8);
                        put_u32(&mut payload, key.columns.len() as u32);
                        for column in &key.columns {
                            payload.extend_from_slice(&column.attnum.to_le_bytes());
                            match &column.expression {
                                Some(expression) => {
                                    payload.push(1);
                                    put_str(&mut payload, expression);
                                }
                                None => payload.push(0),
                            }
                        }
                    }
                    None => payload.push(u8::MAX),
                }
                match &relation.partition_bound {
                    Some(bound) => encode_partition_bound(&mut payload, bound),
                    None => payload.push(0),
                }
            }
        }
        for index in self.indexes.values() {
            let entry = &index.entry;
            payload.push(b'I');
            put_u32(&mut payload, entry.oid.value());
            put_u32(&mut payload, entry.namespace.value());
            put_u32(&mut payload, entry.relation.value());
            put_u32(&mut payload, entry.access_method.value());
            payload.push(u8::from(entry.unique));
            payload.push(u8::from(entry.primary));
            put_u32(&mut payload, entry.columns.len() as u32);
            for column in &entry.columns {
                payload.extend_from_slice(&column.to_le_bytes());
            }
            put_u32(&mut payload, entry.expressions.len() as u32);
            for expression in &entry.expressions {
                put_str(&mut payload, expression);
            }
            match &entry.predicate {
                Some(predicate) => {
                    payload.push(1);
                    put_str(&mut payload, predicate);
                }
                None => payload.push(0),
            }
            put_str(&mut payload, &entry.name);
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

/// Turns index-only scans into ordinary index scans. The executor's
/// index-only path needs covering payloads, which the server index adapter
/// does not store, so the heap fetch is always kept.
fn rewrite_index_only(plan: Plan) -> Plan {
    match plan {
        Plan::IndexOnlyScan(node) => Plan::IndexScan(rusty_planner::plan::IndexScan {
            rte_index: node.rte_index,
            alias: node.alias,
            relation_name: node.relation_name,
            relation_oid: node.relation_oid,
            index_name: node.index_name,
            index_oid: node.index_oid,
            index_cond: node.index_cond,
            filter: node.filter,
            pathkeys: node.pathkeys,
            schema: node.schema,
            stats: node.stats,
        }),
        Plan::Filter(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            Plan::Filter(node)
        }
        Plan::Project(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            Plan::Project(node)
        }
        Plan::Sort(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            rewrite_sort_columns(Plan::Sort(node))
        }
        Plan::Limit(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            Plan::Limit(node)
        }
        Plan::HashAggregate(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            Plan::HashAggregate(node)
        }
        Plan::NestedLoopJoin(mut node) => {
            node.left = Box::new(rewrite_index_only(*node.left));
            node.right = Box::new(rewrite_index_only(*node.right));
            Plan::NestedLoopJoin(node)
        }
        Plan::HashJoin(mut node) => {
            node.build = Box::new(rewrite_index_only(*node.build));
            node.probe = Box::new(rewrite_index_only(*node.probe));
            Plan::HashJoin(node)
        }
        Plan::Insert(mut node) => {
            node.source = Box::new(rewrite_index_only(*node.source));
            Plan::Insert(node)
        }
        Plan::Update(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            Plan::Update(node)
        }
        Plan::Delete(mut node) => {
            node.input = Box::new(rewrite_index_only(*node.input));
            Plan::Delete(node)
        }
        other => other,
    }
}

/// Makes a sort above a projection resolvable by extending the projection with
/// the sort expressions, then trimming them from the output.
fn rewrite_sort_columns(plan: Plan) -> Plan {
    let Plan::Sort(mut sort) = plan else {
        return plan;
    };
    let Plan::Project(mut project) = *sort.input else {
        return Plan::Sort(sort);
    };
    let original_targets = project.target_list.clone();
    let original_schema = project.schema.clone();
    let original_stats = project.stats;
    for key in &sort.sort_keys {
        if project
            .target_list
            .iter()
            .any(|target| target.expr == key.expr)
        {
            continue;
        }
        let resno = project.target_list.len() + 1;
        project.target_list.push(TargetEntry {
            resno,
            name: "?sort?".to_owned(),
            expr: key.expr.clone(),
        });
        project
            .schema
            .push(PlanColumn::new("?sort?", key.expr.expr_type()));
    }
    if project.target_list.len() == original_targets.len() {
        sort.input = Box::new(Plan::Project(project));
        return Plan::Sort(sort);
    }
    sort.input = Box::new(Plan::Project(project));
    sort.schema = sort.input.schema().to_vec();
    Plan::Project(Project {
        input: Box::new(Plan::Sort(sort)),
        target_list: original_targets,
        schema: original_schema,
        stats: original_stats,
    })
}

/// Compiles and drains a plan with the workspace executor.
fn run_executor(
    catalog: &Catalog,
    plan: &Plan,
    store: Rc<RefCell<HeapStore>>,
    batch_size: usize,
    sink_oid: Option<Oid>,
    params: &[rusty_types::Datum],
    capture: Option<Rc<RefCell<CaptureLog>>>,
) -> Result<Vec<Batch>, DbError> {
    let snapshot = store.borrow().snapshot.clone();
    let mut executor = Executor::with_config(
        ExecConfig::with_batch_size(batch_size.max(1)).with_snapshot(snapshot),
    );
    executor.set_params(params.to_vec());
    let mut oids = BTreeSet::new();
    collect_relation_oids(plan, &mut oids);
    let scan_commands = rls_scan_commands(plan);
    for oid in oids {
        let relation_oid = Oid::new(oid);
        let schema = relation_schema(catalog, relation_oid)?;
        let mapping = column_mapping(catalog, relation_oid)?;
        let defaults = relation_defaults(catalog, relation_oid)?;
        executor.register_provider(
            relation_oid,
            HeapProvider {
                store: Rc::clone(&store),
                oid: relation_oid,
                schema,
                mapping,
                defaults,
                method: relation_access_method(catalog, relation_oid)?,
                command: scan_commands
                    .get(&oid)
                    .copied()
                    .unwrap_or(RlsCommand::Select),
            },
        );
    }
    if let Some(sink_oid) = sink_oid {
        let schema = relation_schema(catalog, sink_oid)?;
        if let Some(log) = capture {
            let sink: Rc<RefCell<dyn TableSink>> =
                Rc::new(RefCell::new(CaptureSink { schema, log }));
            executor.register_shared_sink(sink_oid, sink);
        } else {
            executor.register_sink(
                sink_oid,
                HeapSink {
                    store: Rc::clone(&store),
                    schema,
                    method: relation_access_method(catalog, sink_oid)?,
                },
            );
        }
    }
    let index_oids: Vec<u32> = store.borrow().indexes.keys().copied().collect();
    for oid in index_oids {
        executor.register_index(
            Oid::new(oid),
            ServerIndexProvider {
                store: Rc::clone(&store),
                oid: Oid::new(oid),
            },
        );
    }
    executor.execute(plan).map_err(exec_error)
}

/// Collects the relation OIDs a plan scans.
fn collect_relation_oids(plan: &Plan, out: &mut BTreeSet<u32>) {
    match plan {
        Plan::SeqScan(scan) => {
            out.insert(scan.relation_oid.value());
        }
        Plan::IndexScan(scan) => {
            out.insert(scan.relation_oid.value());
        }
        Plan::IndexOnlyScan(scan) => {
            out.insert(scan.relation_oid.value());
        }
        Plan::BitmapHeapScan(scan) => {
            out.insert(scan.relation_oid.value());
        }
        Plan::Insert(node) => {
            out.insert(node.relation_oid.value());
        }
        _ => {}
    }
    for child in plan.children() {
        collect_relation_oids(child, out);
    }
}

/// Maps scanned relation OIDs to the row-level security command that reads
/// them. The target relation of an UPDATE or DELETE uses that command's
/// policies; every other scan uses SELECT policies.
fn rls_scan_commands(plan: &Plan) -> BTreeMap<u32, RlsCommand> {
    let mut commands = BTreeMap::new();
    collect_rls_scan_commands(plan, RlsCommand::Select, &mut commands);
    commands
}

fn collect_rls_scan_commands(
    plan: &Plan,
    command: RlsCommand,
    out: &mut BTreeMap<u32, RlsCommand>,
) {
    match plan {
        Plan::SeqScan(scan) => {
            out.insert(scan.relation_oid.value(), command);
        }
        Plan::IndexScan(scan) => {
            out.insert(scan.relation_oid.value(), command);
        }
        Plan::IndexOnlyScan(scan) => {
            out.insert(scan.relation_oid.value(), command);
        }
        Plan::BitmapHeapScan(scan) => {
            out.insert(scan.relation_oid.value(), command);
        }
        Plan::Update(node) => {
            collect_rls_scan_commands(&node.input, RlsCommand::Select, out);
            out.insert(node.relation_oid.value(), RlsCommand::Update);
            return;
        }
        Plan::Delete(node) => {
            collect_rls_scan_commands(&node.input, RlsCommand::Select, out);
            out.insert(node.relation_oid.value(), RlsCommand::Delete);
            return;
        }
        _ => {}
    }
    for child in plan.children() {
        collect_rls_scan_commands(child, command, out);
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

/// Evaluates the column defaults of a relation for rows that predate a
/// column addition.
fn relation_defaults(catalog: &Catalog, relation_oid: Oid) -> Result<Vec<Option<Datum>>, DbError> {
    let relation = catalog
        .relation_by_oid(relation_oid)
        .map_err(catalog_error)?;
    Ok(relation
        .visible_attributes()
        .map(|attribute| {
            attribute
                .default_expr
                .as_deref()
                .and_then(|text| eval_constant_expr(text).ok())
        })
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
    if error.code == "23505" {
        ExecError::Plan(format!("unique_violation:{}", error.message))
    } else if error.code == "23514" {
        ExecError::Plan(format!("check_violation:{}", error.message))
    } else if error.code == "23503" {
        ExecError::Plan(format!("foreign_key_violation:{}", error.message))
    } else if error.code == "42501" {
        ExecError::Plan(format!("rls_violation:{}", error.message))
    } else if error.code == "23502" {
        ExecError::Plan(format!("not_null_violation:{}", error.message))
    } else {
        ExecError::Plan(error.message)
    }
}

fn index_error(error: rusty_index::IndexError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, format!("index error: {error}"))
}

fn vacuum_error(error: rusty_vacuum::VacuumError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, format!("vacuum error: {error}"))
}

fn columnar_error(error: rusty_columnar::TableError) -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        format!("columnar storage error: {error}"),
    )
}

fn exec_error(error: ExecError) -> DbError {
    if let ExecError::Plan(message) = &error {
        if let Some(detail) = message.strip_prefix("unique_violation:") {
            return DbError::new("23505", detail.to_owned());
        }
        if let Some(detail) = message.strip_prefix("check_violation:") {
            return DbError::new("23514", detail.to_owned());
        }
        if let Some(detail) = message.strip_prefix("foreign_key_violation:") {
            return DbError::new("23503", detail.to_owned());
        }
        if let Some(detail) = message.strip_prefix("rls_violation:") {
            return DbError::new("42501", detail.to_owned());
        }
        if let Some(detail) = message.strip_prefix("not_null_violation:") {
            return DbError::new("23502", detail.to_owned());
        }
    }
    DbError::new(error.sqlstate(), error.to_string())
}

/// The data format of a COPY operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyFormatKind {
    Text,
    Csv,
    Binary,
}

/// Parsed COPY options.
#[derive(Clone, Copy, Debug)]
struct CopyOptions {
    format: CopyFormatKind,
    delimiter: u8,
    header: bool,
}

fn copy_option_text(value: Option<&rusty_sql::ast::CopyOptionValue>) -> Option<String> {
    match value {
        Some(
            rusty_sql::ast::CopyOptionValue::Word(text)
            | rusty_sql::ast::CopyOptionValue::String(text)
            | rusty_sql::ast::CopyOptionValue::Number(text),
        ) => Some(text.clone()),
        _ => None,
    }
}

/// Returns the COPY wire format that a COPY statement requests.
pub(crate) fn copy_wire_format(statement: &CopyStmt) -> Result<rusty_pgwire::CopyFormat, DbError> {
    Ok(match copy_options(statement)?.format {
        CopyFormatKind::Binary => rusty_pgwire::CopyFormat::Binary,
        CopyFormatKind::Text | CopyFormatKind::Csv => rusty_pgwire::CopyFormat::Text,
    })
}

fn copy_options(statement: &CopyStmt) -> Result<CopyOptions, DbError> {
    let mut options = CopyOptions {
        format: if statement.binary { CopyFormatKind::Binary } else { CopyFormatKind::Text },
        delimiter: b'\t',
        header: false,
    };
    let mut delimiter_set = false;
    for option in &statement.options {
        let name = option.name.to_ascii_uppercase();
        let value_text = copy_option_text(option.value.as_ref());
        let value = value_text.as_deref();
        match name.as_str() {
            "FORMAT" => {
                options.format = match value.unwrap_or("").to_ascii_uppercase().as_str() {
                    "CSV" => CopyFormatKind::Csv,
                    "TEXT" => CopyFormatKind::Text,
                    "BINARY" => CopyFormatKind::Binary,
                    other => {
                        return Err(DbError::feature_not_supported(&format!(
                            "COPY format {other}"
                        )));
                    }
                };
            }
            "CSV" => options.format = CopyFormatKind::Csv,
            "BINARY" => options.format = CopyFormatKind::Binary,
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
        CopyFormatKind::Binary => Vec::new(),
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

fn parse_binary_records(data: &[u8], ncols: usize) -> Result<Vec<Vec<Option<Vec<u8>>>>, DbError> {
    // header
    let header = b"PGCOPY\n\xff\r\n\0";
    if data.len() < header.len() + 8 { return Err(DbError::new("22P04","bad COPY file header")); }
    if &data[..header.len()] != header { return Err(DbError::new("22P04","bad COPY file signature")); }
    let mut pos = header.len();
    let flags = i32::from_be_bytes(data[pos..pos+4].try_into().unwrap()); pos+=4;
    let _ = flags;
    let ext = i32::from_be_bytes(data[pos..pos+4].try_into().unwrap()); pos+=4;
    pos += ext as usize;
    let mut records = Vec::new();
    while pos < data.len() {
        if pos + 2 > data.len() { return Err(DbError::new("22P04","truncated COPY file")); }
        let nf = i16::from_be_bytes(data[pos..pos+2].try_into().unwrap()); pos+=2;
        if nf == -1 { break; }
        if nf as usize != ncols { return Err(DbError::new("22P04","column count mismatch")); }
        let mut row = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            if pos + 4 > data.len() { return Err(DbError::new("22P04","truncated COPY file")); }
            let len = i32::from_be_bytes(data[pos..pos+4].try_into().unwrap()); pos+=4;
            if len == -1 {
                row.push(None);
            } else {
                let n = len as usize;
                if pos + n > data.len() { return Err(DbError::new("22P04","truncated COPY file")); }
                row.push(Some(data[pos..pos+n].to_vec()));
                pos += n;
            }
        }
        records.push(row);
    }
    Ok(records)
}

fn format_binary_records(rows: &[Vec<Datum>], type_oids: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PGCOPY\n\xff\r\n\0");
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    for row in rows {
        out.extend_from_slice(&(row.len() as i16).to_be_bytes());
        for (i, value) in row.iter().enumerate() {
            if matches!(value, Datum::Null) {
                out.extend_from_slice(&(-1i32).to_be_bytes());
            } else {
                let bytes = TypeIo::to_binary_oid(type_oids[i], value).unwrap_or_default();
                out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                out.extend_from_slice(&bytes);
            }
        }
    }
    out.extend_from_slice(&(-1i16).to_be_bytes());
    out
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
        CopyFormatKind::Binary => String::new(),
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

/// Computes the `pg_trigger.tgtype` bitmask for a trigger.
fn trigger_tgtype(meta: &TriggerMeta) -> i32 {
    let mut tgtype = if meta.for_each_row { 1 } else { 0 };
    if meta.timing.eq_ignore_ascii_case("BEFORE") {
        tgtype |= 2;
    } else if meta.timing.eq_ignore_ascii_case("INSTEAD OF") {
        tgtype |= 64;
    }
    for event in meta.events.split("OR") {
        let event = event.trim();
        if event.eq_ignore_ascii_case("INSERT") {
            tgtype |= 4;
        } else if event.eq_ignore_ascii_case("DELETE") {
            tgtype |= 8;
        } else if event.eq_ignore_ascii_case("UPDATE") {
            tgtype |= 16;
        } else if event.eq_ignore_ascii_case("TRUNCATE") {
            tgtype |= 32;
        }
    }
    tgtype
}

/// Returns whether a trigger's event list includes `event`.
fn trigger_matches_event(events: &str, event: &str) -> bool {
    events
        .split("OR")
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(event))
}

/// Builds trigger `NEW`/`OLD` fields from a relation row.
fn trigger_row_fields(names: &[String], values: &[Datum]) -> Vec<(String, Datum)> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            (
                name.clone(),
                values.get(index).cloned().unwrap_or(Datum::Null),
            )
        })
        .collect()
}

/// Maps the row returned by a BEFORE trigger back into relation column order.
fn apply_trigger_fields(
    names: &[String],
    fields: &[(String, Datum)],
    fallback: &[Datum],
) -> Vec<Datum> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            fields
                .iter()
                .find(|(field, _)| field == name)
                .or_else(|| fields.get(index))
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| fallback.get(index).cloned().unwrap_or(Datum::Null))
        })
        .collect()
}

fn returning_fields(
    target_list: &[rusty_planner::query::TargetEntry],
) -> Vec<rusty_pgwire::FieldDescription> {
    target_list
        .iter()
        .map(|entry| field_description(entry.name.clone(), entry.type_oid()))
        .collect()
}

/// Recursion limit for nested PL/pgSQL function calls.
///
/// Each nested call re-enters statement expansion and execution, so the limit
/// is kept low enough to report `54001` well before the native stack runs out
/// in unoptimized builds.
const MAX_PLPGSQL_CALL_DEPTH: usize = 8;

/// Runs calls to user-defined PL/pgSQL functions from statement expansion.
struct EnginePlpgsqlRunner<'a> {
    inner: &'a mut EngineInner,
    xid: TransactionId,
    command_counter: &'a mut u32,
    batch_size: usize,
    access_method: String,
    session_id: i32,
    user: String,
    database: String,
}

impl crate::user_functions::PlpgsqlRunner for EnginePlpgsqlRunner<'_> {
    fn call_function(&mut self, meta: &FunctionMeta, args: &[Datum]) -> Result<Datum, DbError> {
        self.inner.invoke_plpgsql_function(
            meta,
            args,
            self.xid,
            self.command_counter,
            self.batch_size,
            &self.access_method,
            self.session_id,
            &self.user,
            &self.database,
        )
    }

    fn call_set_function(
        &mut self,
        meta: &FunctionMeta,
        args: &[Datum],
    ) -> Result<Vec<Vec<Datum>>, DbError> {
        let result = self.inner.invoke_plpgsql_call(
            meta,
            args,
            self.xid,
            self.command_counter,
            self.batch_size,
            &self.access_method,
            self.session_id,
            &self.user,
            &self.database,
        )?;
        Ok(result.rows)
    }
}

/// Resolves PL/pgSQL calls made from expressions inside a function body by
/// routing them back through the SPI as a scalar `SELECT`.
struct EngineFunctionResolver {
    functions: BTreeMap<u32, FunctionMeta>,
}

impl FunctionResolver for EngineFunctionResolver {
    fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
        let function_name = name.rsplit('.').next().unwrap_or(name);
        let mut found: Option<&FunctionMeta> = None;
        for meta in self.functions.values() {
            if meta.is_procedure
                || meta.entry.name != function_name
                || meta.entry.arg_types.len() != arg_types.len()
            {
                continue;
            }
            let replace = match found {
                Some(existing) => meta.entry.oid.value() < existing.entry.oid.value(),
                None => true,
            };
            if replace {
                found = Some(meta);
            }
        }
        let meta = found?;
        let input_types: Vec<u32> = meta
            .entry
            .arg_types
            .iter()
            .map(|type_oid| type_oid.value())
            .collect();
        Some(
            FunctionSignature::new(
                meta.entry.name.clone(),
                input_types,
                meta.entry.return_type.value(),
            )
            .with_arg_names(meta.arg_names.clone()),
        )
    }

    fn call(
        &mut self,
        signature: FunctionSignature,
        args: &[Datum],
        spi: &mut dyn Spi,
    ) -> Result<rusty_plpgsql::CallResult, rusty_plpgsql::PlpgsqlError> {
        let placeholders: Vec<String> = (1..=args.len())
            .map(|index| format!("${index}"))
            .collect();
        let sql = format!("SELECT {}({})", signature.name, placeholders.join(", "));
        let result = spi.execute_dynamic(&sql, args)?;
        let value = result
            .rows
            .first()
            .and_then(|row| row.first())
            .cloned()
            .unwrap_or(Datum::Null);
        Ok(rusty_plpgsql::CallResult {
            value,
            rows: Vec::new(),
            notices: Vec::new(),
        })
    }
}

/// A [`Spi`] adapter that runs PL/pgSQL statements on the server engine
/// itself, in the `DO` block's transaction, so effects are visible to later
/// statements of the same session.
struct EngineSpi<'a> {
    inner: &'a mut EngineInner,
    xid: TransactionId,
    command_counter: &'a mut u32,
    batch_size: usize,
    access_method: String,
    session_id: i32,
    user: String,
    database: String,
}

impl Spi for EngineSpi<'_> {
    fn prepare(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiError> {
        rusty_sql::parse_sql(sql).map_err(|error| {
            SpiError::new(
                sqlstate::SYNTAX_ERROR,
                format!("{} at or near \"{}\"", error.message, error.near),
            )
        })?;
        Ok(SpiPlan::new(sql.to_owned(), param_types.to_vec()))
    }

    fn execute(&mut self, plan: &SpiPlan, params: &[Datum]) -> Result<SpiResult, SpiError> {
        let statements = rusty_sql::parse_sql(&plan.sql).map_err(|error| {
            SpiError::new(
                sqlstate::SYNTAX_ERROR,
                format!("{} at or near \"{}\"", error.message, error.near),
            )
        })?;
        let mut result = SpiResult::default();
        for mut statement in statements {
            if matches!(statement, Statement::Empty(_)) {
                continue;
            }
            if !params.is_empty() {
                crate::user_functions::substitute_parameter_datums(&mut statement, params)
                    .map_err(db_to_spi)?;
            }
            *self.command_counter = self.command_counter.saturating_add(1);
            let command_id = CommandId::from_u32(*self.command_counter);
            let snapshot = self.inner.snapshot(command_id);
            let outcome = self.inner.run(
                &statement,
                params,
                &snapshot,
                self.xid,
                command_id,
                self.batch_size.max(1),
                &self.access_method,
                self.session_id,
                &self.user,
                &self.database,
                &mut *self.command_counter,
            );
            let outcome = outcome.map_err(db_to_spi)?;
            result = SpiResult::new(outcome.rows.clone(), outcome.tag.clone())
                .with_columns(
                    outcome
                        .fields
                        .iter()
                        .map(|field| field.name.clone())
                        .collect(),
                )
                .with_column_types(
                    outcome
                        .fields
                        .iter()
                        .map(|field| field.type_oid.max(0) as u32)
                        .collect(),
                );
        }
        Ok(result)
    }
}

/// Converts a server error into the SPI error PL/pgSQL consumes.
fn db_to_spi(error: DbError) -> SpiError {
    let mut converted = SpiError::new(error.code, error.message);
    converted.detail = error.detail;
    converted.hint = error.hint;
    converted
}

/// Converts a PL/pgSQL error into a server error.
fn plpgsql_to_db(error: rusty_plpgsql::PlpgsqlError) -> DbError {
    let mut converted = DbError::new(static_sqlstate(&error.sqlstate), error.message);
    if let Some(detail) = error.detail {
        converted = converted.with_detail(detail.into_string());
    }
    if let Some(hint) = error.hint {
        converted = converted.with_hint(hint.into_string());
    }
    if let Some(position) = error.position {
        converted = converted.with_position(i32::try_from(position + 1).unwrap_or(i32::MAX));
    }
    converted
}

/// Maps a (dynamic) SQLSTATE onto a `'static` code for [`DbError`]; codes
/// outside the recognised set fall back to `XX000`.
fn static_sqlstate(code: &str) -> &'static str {
    match code {
        "00000" => "00000",
        "01000" => "01000",
        "02000" => "02000",
        "08000" => "08000",
        "08003" => "08003",
        "08006" => "08006",
        "0A000" => "0A000",
        "0Z002" => "0Z002",
        "20000" => "20000",
        "21000" => "21000",
        "22001" => "22001",
        "22002" => "22002",
        "22003" => "22003",
        "22004" => "22004",
        "22005" => "22005",
        "22007" => "22007",
        "22008" => "22008",
        "22012" => "22012",
        "22023" => "22023",
        "22P01" => "22P01",
        "22P02" => "22P02",
        "23001" => "23001",
        "23502" => "23502",
        "23503" => "23503",
        "23505" => "23505",
        "23514" => "23514",
        "23P01" => "23P01",
        "24000" => "24000",
        "25001" => "25001",
        "25002" => "25002",
        "25P01" => "25P01",
        "25P02" => "25P02",
        "26000" => "26000",
        "2D000" => "2D000",
        "2F000" => "2F000",
        "34000" => "34000",
        "3B001" => "3B001",
        "3D000" => "3D000",
        "3F000" => "3F000",
        "40001" => "40001",
        "40P01" => "40P01",
        "42000" => "42000",
        "42501" => "42501",
        "42601" => "42601",
        "42602" => "42602",
        "42701" => "42701",
        "42702" => "42702",
        "42703" => "42703",
        "42704" => "42704",
        "42706" => "42706",
        "42710" => "42710",
        "42723" => "42723",
        "42725" => "42725",
        "42804" => "42804",
        "42846" => "42846",
        "42883" => "42883",
        "42P01" => "42P01",
        "42P02" => "42P02",
        "42P05" => "42P05",
        "42P06" => "42P06",
        "42P07" => "42P07",
        "42830" => "42830",
        "44000" => "44000",
        "53100" => "53100",
        "53200" => "53200",
        "53300" => "53300",
        "53400" => "53400",
        "54000" => "54000",
        "54001" => "54001",
        "55000" => "55000",
        "55P02" => "55P02",
        "55P03" => "55P03",
        "57014" => "57014",
        "57P01" => "57P01",
        "57P02" => "57P02",
        "57P03" => "57P03",
        "58030" => "58030",
        "P0001" => "P0001",
        "P0002" => "P0002",
        "P0003" => "P0003",
        "P0004" => "P0004",
        "XX000" => "XX000",
        _ => sqlstate::INTERNAL_ERROR,
    }
}

fn is_write(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) => statement_has_data_modifying_ctes(statement),
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => true,
        Statement::Select(select) => matches!(
            &select.body,
            SelectBody::Simple(simple) if simple.into.is_some()
        ),
        Statement::Explain(explain) => explain.analyze && is_write(explain.statement.as_ref()),
        Statement::CreateTable(_)
        | Statement::CreateTableAs(_)
        | Statement::CreateMaterializedView(_)
        | Statement::CreateIndex(_)
        | Statement::CreateView(_)
        | Statement::CreateSchema(_)
        | Statement::CreateSequence(_)
        | Statement::CreateType(_)
        | Statement::CreateDomain(_)
        | Statement::CreateFunction(_)
        | Statement::CreateLanguage(_)
        | Statement::CreateTablespace(_)
        | Statement::AlterTablespace(_)
        | Statement::CreateCast(_)
        | Statement::CreateTransform(_)
        | Statement::CreateAggregate(_)
        | Statement::CreateEventTrigger(_)
        | Statement::AlterEventTrigger(_)
        | Statement::CreateOperator(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateConversion(_)
        | Statement::CreateAccessMethod(_)
        | Statement::CreateExtension(_)
        | Statement::AlterExtension(_)
        | Statement::CreateTextSearch(_)
        | Statement::AlterTextSearch(_)
        | Statement::CreateTextSearch(_)
        | Statement::AlterTextSearch(_)
        | Statement::CreateExtension(_)
        | Statement::AlterExtension(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignTable(_)
        | Statement::ImportForeignSchema(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateDatabase(_)
        | Statement::CreateRole(_)
        | Statement::Grant(_)
        | Statement::CreateTrigger(_)
        | Statement::CreatePolicy(_)
        | Statement::AlterTable(_)
        | Statement::AlterSchema(_)
        | Statement::AlterSequence(_)
        | Statement::AlterType(_)
        | Statement::AlterDomain(_)
        | Statement::AlterDatabase(_)
        | Statement::AlterRole(_)
        | Statement::AlterPolicy(_)
        | Statement::Truncate(_)
        | Statement::Lock(_)
        | Statement::Vacuum(_)
        | Statement::Analyze(_)
        | Statement::Cluster(_)
        | Statement::Reindex(_)
        | Statement::RefreshMaterializedView(_)
        | Statement::Comment(_)
        | Statement::SecurityLabel(_)
        | Statement::CreatePublication(_)
        | Statement::AlterPublication(_)
        | Statement::CreateSubscription(_)
        | Statement::AlterSubscription(_)
        | Statement::CreateStatistics(_)
        | Statement::AlterStatistics(_)
        | Statement::CreateCollation(_)
        | Statement::AlterCollation(_) => true,
        Statement::Drop(_) => true,
        Statement::Do(_) => true,
        Statement::Call(_) => true,
        Statement::Utility(utility)
            if matches!(utility.kind.as_str(), "REFRESH" | "DROP OWNED" | "REASSIGN OWNED") =>
        {
            true
        }
        _ => false,
    }
}

fn parse_owned_role_list(text: &str) -> Result<Vec<String>, DbError> {
    let tokens = sql_tokens(text);
    let by_idx = tokens
        .iter()
        .position(|t| t.eq_ignore_ascii_case("by"))
        .ok_or_else(|| DbError::new("42601", "DROP OWNED requires BY clause"))?;
    let mut names = Vec::new();
    let mut i = by_idx + 1;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.eq_ignore_ascii_case("cascade") || tok.eq_ignore_ascii_case("restrict") {
            break;
        }
        if tok == "," {
            i += 1;
            continue;
        }
        names.push(normalize_role_token(tok));
        i += 1;
        if i < tokens.len() && tokens[i] == "," {
            i += 1;
        }
    }
    if names.is_empty() {
        return Err(DbError::new("42601", "DROP OWNED requires at least one role"));
    }
    Ok(names)
}

fn parse_reassign_owned_roles(text: &str) -> Result<(Vec<String>, String), DbError> {
    let tokens = sql_tokens(text);
    let by_idx = tokens
        .iter()
        .position(|t| t.eq_ignore_ascii_case("by"))
        .ok_or_else(|| DbError::new("42601", "REASSIGN OWNED requires BY clause"))?;
    let to_idx = tokens
        .iter()
        .rposition(|t| t.eq_ignore_ascii_case("to"))
        .ok_or_else(|| DbError::new("42601", "REASSIGN OWNED requires TO clause"))?;
    if to_idx <= by_idx + 1 {
        return Err(DbError::new(
            "42601",
            "REASSIGN OWNED requires at least one old role",
        ));
    }
    let mut old_roles = Vec::new();
    let mut i = by_idx + 1;
    while i < to_idx {
        let tok = &tokens[i];
        if tok == "," {
            i += 1;
            continue;
        }
        old_roles.push(normalize_role_token(tok));
        i += 1;
        if i < to_idx && tokens[i] == "," {
            i += 1;
        }
    }
    if old_roles.is_empty() {
        return Err(DbError::new(
            "42601",
            "REASSIGN OWNED requires at least one old role",
        ));
    }
    let new_tokens: Vec<&String> = tokens
        .iter()
        .skip(to_idx + 1)
        .filter(|t| t.as_str() != ",")
        .collect();
    if new_tokens.is_empty() {
        return Err(DbError::new("42601", "REASSIGN OWNED requires a new role"));
    }
    let new_role = normalize_role_token(new_tokens[0]);
    Ok((old_roles, new_role))
}

fn normalize_role_token(token: &str) -> String {
    if token.len() >= 2 && token.starts_with('"') && token.ends_with('"') {
        token[1..token.len() - 1].replace("\"\"", "\"")
    } else {
        token.to_ascii_lowercase()
    }
}

/// Splits a raw option value into the words [`Engine::resolve_declared_type`]
/// expects, dropping a single pair of surrounding quotes.
fn type_words(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    let unquoted = trimmed
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')))
        .unwrap_or(trimmed);
    unquoted
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn sql_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == ',' {
            chars.next();
            tokens.push(",".to_string());
            continue;
        }
        if ch == ';' {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut ident = String::from("\"");
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        ident.push('"');
                        ident.push('"');
                        chars.next();
                        continue;
                    }
                    ident.push('"');
                    break;
                }
                ident.push(c);
            }
            tokens.push(ident);
            continue;
        }
        if ch == '\'' {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                        continue;
                    }
                    break;
                }
            }
            continue;
        }
        let mut word = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == ',' || c == ';' || c == '(' || c == ')' {
                break;
            }
            word.push(c);
            chars.next();
        }
        if !word.is_empty() {
            tokens.push(word);
        }
    }
    tokens
}

fn statement_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateTableAs(_) => "CREATE TABLE AS",
        Statement::CreateMaterializedView(_) => "CREATE MATERIALIZED VIEW",
        Statement::RefreshMaterializedView(_) => "REFRESH MATERIALIZED VIEW",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::CreateView(_) => "CREATE VIEW",
        Statement::CreateSchema(_) => "CREATE SCHEMA",
        Statement::CreateSequence(_) => "CREATE SEQUENCE",
        Statement::CreateType(_) => "CREATE TYPE",
        Statement::CreateDomain(_) => "CREATE DOMAIN",
        Statement::CreateFunction(_) => "CREATE FUNCTION",
        Statement::CreateLanguage(_) => "CREATE LANGUAGE",
        Statement::CreateTablespace(_) => "CREATE TABLESPACE",
        Statement::AlterTablespace(_) => "ALTER TABLESPACE",
        Statement::CreateCast(_) => "CREATE CAST",
        Statement::CreateTransform(_) => "CREATE TRANSFORM",
        Statement::CreateAggregate(_) => "CREATE AGGREGATE",
        Statement::CreateEventTrigger(_) => "CREATE EVENT TRIGGER",
        Statement::AlterEventTrigger(_) => "ALTER EVENT TRIGGER",
        Statement::CreateOperator(_) => "CREATE OPERATOR",
        Statement::CreateOperatorClass(_) => "CREATE OPERATOR CLASS",
        Statement::CreateOperatorFamily(_) => "CREATE OPERATOR FAMILY",
        Statement::CreateConversion(_) => "CREATE CONVERSION",
        Statement::CreateAccessMethod(_) => "CREATE ACCESS METHOD",
        Statement::CreateExtension(_) => "CREATE EXTENSION",
        Statement::AlterExtension(_) => "ALTER EXTENSION",
        Statement::CreateTextSearch(stmt) => match stmt.kind {
            rusty_sql::ast::TextSearchKind::Configuration => "CREATE TEXT SEARCH CONFIGURATION",
            rusty_sql::ast::TextSearchKind::Dictionary => "CREATE TEXT SEARCH DICTIONARY",
            rusty_sql::ast::TextSearchKind::Parser => "CREATE TEXT SEARCH PARSER",
            rusty_sql::ast::TextSearchKind::Template => "CREATE TEXT SEARCH TEMPLATE",
        },
        Statement::AlterTextSearch(stmt) => match stmt.kind {
            rusty_sql::ast::TextSearchKind::Configuration => "ALTER TEXT SEARCH CONFIGURATION",
            rusty_sql::ast::TextSearchKind::Dictionary => "ALTER TEXT SEARCH DICTIONARY",
            rusty_sql::ast::TextSearchKind::Parser => "ALTER TEXT SEARCH PARSER",
            rusty_sql::ast::TextSearchKind::Template => "ALTER TEXT SEARCH TEMPLATE",
        },
        Statement::CreateForeignDataWrapper(_) => "CREATE FOREIGN DATA WRAPPER",
        Statement::CreateServer(_) => "CREATE SERVER",
        Statement::AlterServer(_) => "ALTER SERVER",
        Statement::CreateUserMapping(_) => "CREATE USER MAPPING",
        Statement::AlterUserMapping(_) => "ALTER USER MAPPING",
        Statement::CreateForeignDataWrapper(_) => "CREATE FOREIGN DATA WRAPPER",
        Statement::CreateServer(_) => "CREATE SERVER",
        Statement::AlterServer(_) => "ALTER SERVER",
        Statement::CreateUserMapping(_) => "CREATE USER MAPPING",
        Statement::AlterUserMapping(_) => "ALTER USER MAPPING",
        Statement::CreateForeignTable(_) => "CREATE FOREIGN TABLE",
        Statement::ImportForeignSchema(_) => "IMPORT FOREIGN SCHEMA",
        Statement::CreateOperatorClass(_) => "CREATE OPERATOR CLASS",
        Statement::CreateOperatorFamily(_) => "CREATE OPERATOR FAMILY",
        Statement::CreateDatabase(_) => "CREATE DATABASE",
        Statement::CreateRole(_) => "CREATE ROLE",
        Statement::Grant(_) => "GRANT",
        Statement::CreateTrigger(_) => "CREATE TRIGGER",
        Statement::CreatePolicy(_) => "CREATE POLICY",
        Statement::CreateStatistics(_) => "CREATE STATISTICS",
        Statement::AlterStatistics(_) => "ALTER STATISTICS",
        Statement::CreateCollation(_) => "CREATE COLLATION",
        Statement::AlterCollation(_) => "ALTER COLLATION",
        Statement::Drop(_) => "DROP",
        Statement::AlterTable(_) => "ALTER TABLE",
        Statement::AlterSchema(_) => "ALTER SCHEMA",
        Statement::AlterSequence(_) => "ALTER SEQUENCE",
        Statement::AlterType(_) => "ALTER TYPE",
        Statement::AlterDomain(_) => "ALTER DOMAIN",
        Statement::AlterDatabase(_) => "ALTER DATABASE",
        Statement::AlterRole(_) => "ALTER ROLE",
        Statement::AlterPolicy(_) => "ALTER POLICY",
        Statement::AlterSystem(_) => "ALTER SYSTEM",
        Statement::Truncate(_) => "TRUNCATE",
        Statement::Lock(_) => "LOCK TABLE",
        Statement::Transaction(_) => "transaction control",
        Statement::Set(_) => "SET",
        Statement::Show(_) => "SHOW",
        Statement::Explain(_) => "EXPLAIN",
        Statement::Copy(_) => "COPY",
        Statement::Prepare(_) => "PREPARE",
        Statement::PrepareTransaction(_) => "PREPARE TRANSACTION",
        Statement::CommitPrepared(_) => "COMMIT PREPARED",
        Statement::RollbackPrepared(_) => "ROLLBACK PREPARED",
        Statement::Execute(_) => "EXECUTE",
        Statement::Deallocate(_) => "DEALLOCATE",
        Statement::Discard(_) => "DISCARD",
        Statement::Load(_) => "LOAD",
        Statement::Listen(_) => "LISTEN",
        Statement::Unlisten(_) => "UNLISTEN",
        Statement::Notify(_) => "NOTIFY",
        Statement::Vacuum(_) => "VACUUM",
        Statement::Analyze(_) => "ANALYZE",
        Statement::Cluster(_) => "CLUSTER",
        Statement::Reindex(_) => "REINDEX",
        Statement::Comment(_) => "COMMENT",
        Statement::SecurityLabel(_) => "SECURITY LABEL",
        Statement::Do(_) => "DO",
        Statement::Call(_) => "CALL",
        Statement::Merge(_) => "MERGE",
        Statement::Empty(_) => "empty statement",
        _ => "statement",
    }
}

/// Validates a column `COLLATE` clause.
///
/// The engine does not store a per-column collation: the built-in collations
/// all use the same comparison behaviour, so known names are accepted and
/// unknown ones are rejected like PostgreSQL does.
fn validate_collation_name(collation: &ObjectName) -> Result<(), DbError> {
    let parts: Vec<&str> = collation.parts.iter().map(|part| part.value.as_str()).collect();
    let name = parts.last().copied().unwrap_or("");
    let qualified_ok = parts.len() <= 1
        || (parts.len() == 2 && parts[0].eq_ignore_ascii_case("pg_catalog"));
    let known = matches!(
        name.to_ascii_lowercase().as_str(),
        "c" | "posix" | "default" | "ucs_basic" | "c.utf-8" | "c.utf8"
    );
    if qualified_ok && known {
        Ok(())
    } else {
        Err(DbError::new(
            "42704",
            format!(
                "collation \"{}\" for encoding \"UTF8\" does not exist",
                parts.join(".")
            ),
        ))
    }
}

/// Returns whether a function name is a built-in aggregate.
fn is_generation_aggregate(name: &str) -> bool {
    matches!(
        name,
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "array_agg"
            | "string_agg"
            | "json_agg"
            | "jsonb_agg"
            | "json_object_agg"
            | "jsonb_object_agg"
            | "percentile_cont"
            | "percentile_disc"
            | "mode"
    )
}

/// Validates a generated column expression against the table's columns.
fn validate_generated_expression(
    expr: &Expr,
    owner_attnum: i16,
    owner_name: &str,
    columns: &[(String, i16)],
    generated_attnums: &BTreeSet<i16>,
) -> Result<(), DbError> {
    match &expr.kind {
        ExprKind::ColumnRef(reference) => {
            let name = reference
                .parts
                .last()
                .map(|part| part.value.as_str())
                .unwrap_or("");
            let Some((_, attnum)) = columns.iter().find(|(column, _)| column == name) else {
                return Err(DbError::undefined_column(name));
            };
            if *attnum == owner_attnum {
                return Err(DbError::new(
                    "42P17",
                    format!("generated column \"{owner_name}\" cannot reference itself"),
                ));
            }
            if generated_attnums.contains(attnum) {
                return Err(DbError::new(
                    "42P17",
                    format!(
                        "generated column \"{owner_name}\" references another generated column \"{name}\""
                    ),
                ));
            }
            Ok(())
        }
        ExprKind::Subquery(_)
        | ExprKind::Exists(_)
        | ExprKind::ArraySubquery(_)
        | ExprKind::InSubquery { .. } => Err(DbError::new(
            "0A000",
            "cannot use subquery in column generation expression",
        )),
        ExprKind::Function(call) => {
            if call.over.is_some() {
                return Err(DbError::new(
                    "42P20",
                    "window functions are not allowed in column generation expression",
                ));
            }
            let name = call
                .name
                .parts
                .last()
                .map(|part| part.value.to_ascii_lowercase())
                .unwrap_or_default();
            if is_generation_aggregate(&name) {
                return Err(DbError::new(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "aggregate functions are not allowed in column generation expression",
                ));
            }
            for arg in &call.args {
                let rusty_sql::ast::FunctionArg::Expr(arg) = arg;
                validate_generated_expression(
                    arg,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            for item in call.order_by.iter().chain(call.within_group.iter()) {
                validate_generated_expression(
                    &item.expr,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            if let Some(filter) = &call.filter {
                validate_generated_expression(
                    filter,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::FieldAccess { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Nested(inner) => validate_generated_expression(
            inner,
            owner_attnum,
            owner_name,
            columns,
            generated_attnums,
        ),
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            validate_generated_expression(
                left,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            validate_generated_expression(
                right,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            validate_generated_expression(
                inner,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            validate_generated_expression(
                low,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            validate_generated_expression(
                high,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )
        }
        ExprKind::InList {
            expr: inner, list, ..
        } => {
            validate_generated_expression(
                inner,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            for item in list {
                validate_generated_expression(
                    item,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            validate_generated_expression(
                inner,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            validate_generated_expression(
                pattern,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            if let Some(escape) = escape {
                validate_generated_expression(
                    escape,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::Case(case) => {
            if let Some(operand) = &case.operand {
                validate_generated_expression(
                    operand,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            for branch in &case.whens {
                validate_generated_expression(
                    &branch.condition,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
                validate_generated_expression(
                    &branch.result,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            if let Some(else_result) = &case.else_result {
                validate_generated_expression(
                    else_result,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::Subscript {
            expr: inner,
            lower,
            upper,
            ..
        } => {
            validate_generated_expression(
                inner,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            if let Some(lower) = lower {
                validate_generated_expression(
                    lower,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            if let Some(upper) = upper {
                validate_generated_expression(
                    upper,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => {
            for item in items {
                validate_generated_expression(
                    item,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::AnyAll(anyall) => {
            validate_generated_expression(
                &anyall.left,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            match &anyall.right {
                rusty_sql::ast::AnyAllRight::Array(inner) => validate_generated_expression(
                    inner,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                ),
                rusty_sql::ast::AnyAllRight::Subquery(_) => Err(DbError::new(
                    "0A000",
                    "cannot use subquery in column generation expression",
                )),
            }
        }
        ExprKind::Interval(interval) => {
            if let Some(precision) = &interval.precision {
                validate_generated_expression(
                    precision,
                    owner_attnum,
                    owner_name,
                    columns,
                    generated_attnums,
                )?;
            }
            Ok(())
        }
        ExprKind::JsonFunction(function) => {
            validate_generated_expression(
                &function.context,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            validate_generated_expression(
                &function.path,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            for behavior in [&function.on_empty, &function.on_error]
                .into_iter()
                .flatten()
            {
                if let Some(expr) = &behavior.expr {
                    validate_generated_expression(
                        expr,
                        owner_attnum,
                        owner_name,
                        columns,
                        generated_attnums,
                    )?;
                }
            }
            Ok(())
        }
        ExprKind::JsonTable(table) => {
            validate_generated_expression(
                &table.context,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            validate_generated_expression(
                &table.path,
                owner_attnum,
                owner_name,
                columns,
                generated_attnums,
            )?;
            for column in &table.columns {
                if let Some(path) = &column.path {
                    validate_generated_expression(
                        path,
                        owner_attnum,
                        owner_name,
                        columns,
                        generated_attnums,
                    )?;
                }
                for behavior in [&column.on_empty, &column.on_error]
                    .into_iter()
                    .flatten()
                {
                    if let Some(expr) = &behavior.expr {
                        validate_generated_expression(
                            expr,
                            owner_attnum,
                            owner_name,
                            columns,
                            generated_attnums,
                        )?;
                    }
                }
            }
            Ok(())
        }
        ExprKind::Literal(_)
        | ExprKind::CurrentDate
        | ExprKind::CurrentTime(_)
        | ExprKind::CurrentTimestamp(_)
        | ExprKind::LocalTime(_)
        | ExprKind::LocalTimestamp(_)
        | ExprKind::Parameter(_)
        | ExprKind::TypedLiteral(_)
        | ExprKind::Default
        | ExprKind::Error => Ok(()),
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
        ColumnConstraintKind::Identity { .. } => "IDENTITY",
        ColumnConstraintKind::Generated { .. } => "GENERATED",
    }
}

/// Options requested by a `CREATE TABLE ... (LIKE source ...)` clause.
#[derive(Clone, Copy, Default)]
struct TableLikeOptions {
    /// Copy column defaults.
    defaults: bool,
    /// Copy CHECK constraints.
    constraints: bool,
    /// Copy indexes.
    indexes: bool,
    /// Copy generated column expressions.
    generated: bool,
}

/// Parses the `INCLUDING`/`EXCLUDING` options of a `LIKE` clause.
fn table_like_options(options: &[String]) -> TableLikeOptions {
    let mut flags = TableLikeOptions::default();
    for option in options {
        let mut parts = option.split_whitespace();
        let action = parts.next().unwrap_or_default().to_ascii_uppercase();
        let what = parts.next().unwrap_or_default().to_ascii_uppercase();
        let include = match action.as_str() {
            "INCLUDING" => true,
            "EXCLUDING" => false,
            _ => continue,
        };
        match what.as_str() {
            "ALL" => {
                flags.defaults = include;
                flags.constraints = include;
                flags.indexes = include;
                flags.generated = include;
            }
            "DEFAULTS" => flags.defaults = include,
            "CONSTRAINTS" => flags.constraints = include,
            "INDEXES" => flags.indexes = include,
            "GENERATED" => flags.generated = include,
            // COMMENTS, COMPRESSION, STATISTICS and STORAGE have no engine
            // metadata to copy.
            _ => {}
        }
    }
    flags
}

/// Maps a serial pseudo-type name to the integer type OID it expands to.
fn serial_type_oid(words: &[String]) -> Option<u32> {
    if words.len() != 1 {
        return None;
    }
    match words[0].to_ascii_lowercase().as_str() {
        "serial" | "serial4" => Some(oid::OID_INT4),
        "bigserial" | "serial8" => Some(oid::OID_INT8),
        "smallserial" | "serial2" => Some(oid::OID_INT2),
        _ => None,
    }
}

/// Maps a built-in SQL type name to its PostgreSQL type OID.
fn builtin_type_oid(words: &[String]) -> Option<u32> {
    let word = words
        .first()
        .map(|word| word.to_ascii_lowercase())
        .unwrap_or_default();
    match word.as_str() {
        "bool" | "boolean" => Some(oid::OID_BOOL),
        "int2" | "smallint" => Some(oid::OID_INT2),
        "int4" | "int" | "integer" => Some(oid::OID_INT4),
        "int8" | "bigint" => Some(oid::OID_INT8),
        "text" | "varchar" | "char" | "character" | "bpchar" => Some(oid::OID_TEXT),
        "name" => Some(oid::OID_NAME),
        "numeric" | "decimal" => Some(oid::OID_NUMERIC),
        "float4" | "real" => Some(oid::OID_FLOAT4),
        "float8" | "double" => Some(oid::OID_FLOAT8),
        "date" => Some(oid::OID_DATE),
        "time" => Some(oid::OID_TIME),
        "timetz" => Some(oid::OID_TIMETZ),
        "timestamp" => Some(oid::OID_TIMESTAMP),
        "timestamptz" => Some(oid::OID_TIMESTAMPTZ),
        "interval" => Some(oid::OID_INTERVAL),
        "json" => Some(oid::OID_JSON),
        "jsonb" => Some(oid::OID_JSONB),
        "jsonpath" => Some(oid::OID_JSONPATH),
        "tsvector" => Some(oid::OID_TSVECTOR),
        "tsquery" => Some(oid::OID_TSQUERY),
        "uuid" => Some(oid::OID_UUID),
        "bytea" => Some(oid::OID_BYTEA),
        "inet" => Some(oid::OID_INET),
        "cidr" => Some(oid::OID_CIDR),
        "macaddr" => Some(oid::OID_MACADDR),
        "macaddr8" => Some(oid::OID_MACADDR8),
        "money" => Some(oid::OID_MONEY),
        "xml" => Some(oid::OID_XML),
        "bit" => Some(oid::OID_BIT),
        "varbit" | "bit varying" => Some(oid::OID_VARBIT),
        "oid" => Some(oid::OID_OID),
        "trigger" => Some(oid::OID_TRIGGER),
        "event_trigger" => Some(oid::OID_EVENT_TRIGGER),
        _ => None,
    }
}

// DDL definition snapshots backing the `pg_get_*` builtins, keyed by cluster
// data directory. Each thread that evaluates functions (the engine loop and
// each session) names the cluster it belongs to, so concurrently running
// servers never observe another cluster's definitions.
static CATALOG_INTROSPECT_SNAPSHOTS: Mutex<BTreeMap<PathBuf, Arc<CatalogIntrospectData>>> =
    Mutex::new(BTreeMap::new());

thread_local! {
    static CATALOG_INTROSPECT_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Binds the calling thread to the cluster whose definitions `pg_get_*`
/// builtins should report.
pub(crate) fn set_catalog_introspect_dir(dir: Option<&Path>) {
    CATALOG_INTROSPECT_DIR.with(|key| {
        *key.borrow_mut() = dir.map(Path::to_path_buf);
    });
}

fn catalog_introspect_provider() -> Option<Arc<CatalogIntrospectData>> {
    let key = CATALOG_INTROSPECT_DIR.with(|key| key.borrow().clone())?;
    CATALOG_INTROSPECT_SNAPSHOTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()
}

fn install_catalog_introspect(data_dir: &Path, data: CatalogIntrospectData) {
    CATALOG_INTROSPECT_SNAPSHOTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(data_dir.to_path_buf(), Arc::new(data));
    set_catalog_introspect_provider(Some(catalog_introspect_provider));
}

fn relation_path(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("base").join(oid.to_string())
}

/// Per-relation WAL directory for a user heap: `PGDATA/pg_wal/<oid>`.
///
/// System relations use OIDs below 16384 (`rusty_catalog`), so user WAL
/// directories never collide with them.
fn relation_wal_path(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("pg_wal").join(oid.to_string())
}

/// Removes a relation's WAL directory and any segments in it.
fn reset_relation_wal(data_dir: &Path, oid: u32) -> Result<(), DbError> {
    let wal_dir = relation_wal_path(data_dir, oid);
    match fs::remove_dir_all(&wal_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&wal_dir, &error)),
    }
}

/// Replays a heap relation's WAL from LSN zero into `table`.
///
/// Every heap tuple record is dispatched to [`HeapRedo`] and every
/// full-page image to [`HeapPageImageRedo`]. Records from other resource
/// managers are ignored. A missing or empty WAL directory is a no-op.
fn replay_heap_wal(data_dir: &Path, oid: u32, table: &Arc<HeapTable>) -> Result<(), DbError> {
    let wal_dir = relation_wal_path(data_dir, oid);
    let naming = SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE).map_err(wal_error)?;
    let has_wal = wal_dir.join(naming.file_name(0)).exists()
        || wal_dir.join(naming.sealed_file_name(0)).exists();
    if !has_wal {
        return Ok(());
    }
    let mut heap_redo = HeapRedo::new(Arc::clone(table));
    let mut page_redo = HeapPageImageRedo::new(Arc::clone(table));
    let mut reader = WalReader::open(
        &wal_dir,
        TimelineId::FIRST,
        DEFAULT_SEGMENT_SIZE,
        Lsn::ZERO,
    )
    .map_err(wal_error)?;
    while let Some(record) = reader.next_record().map_err(wal_error)? {
        match record.rmid {
            HEAP_RMID => heap_redo.redo(&record).map_err(wal_error)?,
            PAGE_IMAGE_RMID => page_redo.redo(&record).map_err(wal_error)?,
            _ => {}
        }
    }
    Ok(())
}

/// Replaces a relation's WAL with a fresh empty log and starts writing to it.
fn enable_heap_wal(data_dir: &Path, oid: u32, table: &HeapTable) -> Result<(), DbError> {
    reset_relation_wal(data_dir, oid)?;
    table
        .enable_wal(relation_wal_path(data_dir, oid))
        .map_err(heap_error)
}

/// Opens or creates a user heap relation and enables WAL on it.
///
/// Existing WAL is replayed into the heap before a fresh writer is started,
/// because `enable_wal` truncates segment 0. This also recovers a relation
/// whose data file is missing or empty but whose WAL survived.
fn open_heap_storage(data_dir: &Path, oid: u32, path: &Path) -> Result<HeapTable, DbError> {
    let table = if path.exists() {
        HeapTable::open(path).map_err(heap_error)?
    } else {
        HeapTable::create(path).map_err(heap_error)?
    };
    let shared = Arc::new(table);
    replay_heap_wal(data_dir, oid, &shared)?;
    let table = Arc::try_unwrap(shared).map_err(|_| {
        DbError::new(
            sqlstate::INTERNAL_ERROR,
            format!("heap relation {oid} is still shared after WAL replay"),
        )
    })?;
    enable_heap_wal(data_dir, oid, &table)?;
    Ok(table)
}

/// Creates fresh heap storage for a user relation and starts a fresh WAL on it.
///
/// Any WAL from the relation's previous contents is discarded so it cannot
/// resurrect rows after a truncate or rewrite.
fn create_heap_storage(data_dir: &Path, oid: u32, path: &Path) -> Result<HeapTable, DbError> {
    let table = HeapTable::create(path).map_err(heap_error)?;
    enable_heap_wal(data_dir, oid, &table)?;
    Ok(table)
}

fn wal_error(error: rusty_wal::WalError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, format!("WAL error: {error}"))
}

fn columnar_path(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("base").join(format!("{oid}_columnar"))
}

fn index_path(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("base").join(format!("{oid}_index"))
}

fn index_key(index: &IndexStorage, values: &[Datum]) -> Result<Vec<Datum>, DbError> {
    let mut key = Vec::with_capacity(index.key_specs.len());
    for spec in &index.key_specs {
        match spec {
            IndexKeySpec::Column { position } => {
                key.push(values.get(*position).cloned().unwrap_or(Datum::Null));
            }
            IndexKeySpec::Expression { text } => {
                key.push(eval_row_expr(text, &index.column_names, values)?);
            }
        }
    }
    Ok(key)
}

/// Evaluates an index predicate (or `true` for a non-partial index).
fn index_row_matches(index: &IndexStorage, values: &[Datum]) -> Result<bool, DbError> {
    match &index.entry.predicate {
        Some(text) => {
            let value = eval_row_expr(text, &index.column_names, values)?;
            Ok(matches!(value, Datum::Bool(true)))
        }
        None => Ok(true),
    }
}

/// Returns the `DROP` keyword name for a relation kind.
fn drop_kind_name(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table | RelKind::PartitionedTable | RelKind::ToastTable => "TABLE",
        RelKind::Index | RelKind::PartitionedIndex => "INDEX",
        RelKind::Sequence => "SEQUENCE",
        RelKind::View => "VIEW",
        RelKind::MaterializedView => "MATERIALIZED VIEW",
        RelKind::CompositeType => "TYPE",
        RelKind::ForeignTable => "FOREIGN TABLE",
    }
}

/// Resolves the parameter name of `ALTER DATABASE/ROLE ... SET/RESET` to its
/// canonical form.
fn setting_parameter_name(name: &ObjectName) -> Result<String, DbError> {
    let raw = name
        .parts
        .iter()
        .map(|part| part.value.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(canonical) = GucMap::canonical_name(&raw) {
        return Ok(canonical.to_owned());
    }
    if let Some(custom) = GucMap::custom_name(&raw) {
        return Ok(custom);
    }
    Err(DbError::unrecognized_parameter(&raw))
}

/// Applies an `ALTER DATABASE/ROLE ... SET/RESET` action to a settings map.
///
/// The value is validated against the GUC definitions now, so invalid
/// parameters and values fail at `ALTER` time like PostgreSQL, and the
/// canonical value is stored.
fn apply_setting_action(
    settings: &mut BTreeMap<String, String>,
    name: &ObjectName,
    value: &SetValue,
) -> Result<(), DbError> {
    let parameter = setting_parameter_name(name)?;
    let value = match value {
        SetValue::Default | SetValue::Reset => {
            settings.remove(&parameter);
            return Ok(());
        }
        SetValue::FromCurrent => {
            return Err(DbError::feature_not_supported("SET ... FROM CURRENT"));
        }
        SetValue::Values(expressions) => {
            if expressions.is_empty() {
                return Err(DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "SET requires a value",
                ));
            }
            let mut parts = Vec::with_capacity(expressions.len());
            for expression in expressions {
                let text = match &expression.kind {
                    ExprKind::Literal(Literal::String(value)) => value.clone(),
                    ExprKind::Literal(Literal::Number(value)) => value.clone(),
                    ExprKind::Literal(Literal::Boolean(value)) => {
                        if *value { "on" } else { "off" }.to_owned()
                    }
                    ExprKind::Literal(Literal::Null) => {
                        return Err(DbError::invalid_parameter_value(&parameter, "NULL"));
                    }
                    ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
                        reference.parts[0].value.clone()
                    }
                    _ => {
                        return Err(DbError::feature_not_supported(
                            "ALTER DATABASE/ROLE SET with non-constant expressions",
                        ));
                    }
                };
                parts.push(text);
            }
            parts.join(", ")
        }
    };
    let mut probe = GucMap::with_defaults();
    probe
        .set(&parameter, &value, GucSource::Startup)
        .map_err(|error| error.to_db_error())?;
    let canonical = probe.get(&parameter).unwrap_or(&value).to_owned();
    settings.insert(parameter, canonical);
    Ok(())
}

/// Renders an option expression as text.
fn expr_option_text(expr: &Expr) -> String {
    use rusty_sql::ast::Literal;
    match &expr.kind {
        ExprKind::Literal(Literal::String(value)) => value.clone(),
        ExprKind::Literal(Literal::Number(value)) => value.clone(),
        ExprKind::Literal(Literal::Boolean(value)) => value.to_string(),
        ExprKind::Literal(Literal::Null) => "NULL".to_owned(),
        ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
            reference.parts[0].value.clone()
        }
        _ => rusty_sql::deparse_expr(expr),
    }
}

/// Parses a boolean option value.
fn option_value_bool(value: &str) -> Result<bool, DbError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        other => Err(DbError::new(
            "22023",
            format!("invalid value for boolean option: \"{other}\""),
        )),
    }
}

/// Parses a PostgreSQL encoding name into its `pg_database.encoding` code.
fn parse_encoding(value: &str) -> Result<u32, DbError> {
    match value.trim().to_ascii_uppercase().as_str() {
        "UTF8" | "UTF-8" | "UNICODE" => Ok(ENCODING_UTF8),
        "SQL_ASCII" => Ok(0),
        "LATIN1" => Ok(8),
        other => match other.parse::<u32>() {
            Ok(code) => Ok(code),
            Err(_) => Err(DbError::new(
                "22023",
                format!("invalid encoding name \"{value}\""),
            )),
        },
    }
}

/// Evaluates a constant SQL expression.
fn eval_constant_expr(text: &str) -> Result<Datum, DbError> {
    let statements = rusty_sql::parse_sql(&format!("SELECT {text}")).map_err(|error| {
        DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\": {}", error.message),
        )
    })?;
    let Some(Statement::Select(select)) = statements.first() else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    let SelectBody::Simple(simple) = &select.body else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    let Some(item) = simple.targets.first() else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    let rusty_sql::ast::SelectItemKind::Expr(expr) = &item.kind else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    if expr_uses_sequence_function(expr) {
        return Err(DbError::new(
            sqlstate::FEATURE_NOT_SUPPORTED,
            format!("sequence function is not a constant expression: \"{text}\""),
        ));
    }
    let state = SessionState::new(
        GucMap::with_defaults(),
        "postgres".to_owned(),
        "postgres".to_owned(),
        0,
        0,
    );
    crate::exec::eval_expr(&state, expr).map(|value| value.datum)
}

/// Evaluates a constant expression to an `i64`, used by sequence options.
fn eval_i64_expr(expr: &Expr) -> Result<i64, DbError> {
    let text = rusty_sql::deparse_expr(expr);
    let datum = eval_constant_expr(&text)?;
    match datum {
        Datum::Int2(value) => Ok(i64::from(value)),
        Datum::Int4(value) => Ok(i64::from(value)),
        Datum::Int8(value) => Ok(value),
        Datum::Numeric(value) => value
            .to_string()
            .parse::<i64>()
            .map_err(|_| DbError::new("22003", "sequence value is out of range")),
        other => Err(DbError::new(
            "22P02",
            format!("invalid input syntax for type bigint: \"{other}\""),
        )),
    }
}

/// A sequence selected by name or OID in a sequence function call.
enum SequenceTarget {
    /// A possibly schema-qualified relation name.
    Name(String),
    /// A relation OID.
    Oid(u32),
}

/// Returns `true` for the built-in sequence function names.
fn is_sequence_function(name: &str) -> bool {
    matches!(name, "nextval" | "currval" | "setval" | "lastval")
}

/// Builds an `oid` constant expression for a resolved sequence target.
fn sequence_oid_literal(oid: u32, span: rusty_sql::Span) -> ExprKind {
    ExprKind::Cast {
        expr: Box::new(Expr {
            kind: ExprKind::Literal(Literal::Number(oid.to_string())),
            span,
        }),
        type_name: TypeName {
            words: vec!["oid".to_owned()],
            modifiers: Vec::new(),
            array_dims: Vec::new(),
            span,
        },
    }
}

/// Splits a `search_path` GUC value on commas outside double quotes.
fn split_search_path(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '"' {
            if quoted {
                current.push('"');
                if characters.peek() == Some(&'"') {
                    current.push(characters.next().unwrap_or('"'));
                } else {
                    quoted = false;
                }
            } else {
                quoted = true;
                current.push('"');
            }
        } else if character == ',' && !quoted {
            let part = current.trim().to_owned();
            if !part.is_empty() {
                parts.push(part);
            }
            current.clear();
        } else {
            current.push(character);
        }
    }
    let part = current.trim().to_owned();
    if !part.is_empty() {
        parts.push(part);
    }
    parts
}

/// Parses a `search_path` GUC value into catalog identifier entries.
///
/// The `$user` placeholder expands to `user`, `pg_temp` maps to the session's
/// temporary namespace, and entries that are not valid identifiers are
/// ignored. Nonexistent schemas are kept and skipped during resolution.
fn parse_search_path_guc(value: &str, user: &str, temp_namespace: Option<&str>) -> Vec<String> {
    let mut entries = Vec::new();
    for raw in split_search_path(value) {
        let unquoted =
            if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
                raw[1..raw.len() - 1].replace("\"\"", "\"")
            } else {
                raw.clone()
            };
        if unquoted == "$user" {
            entries.push(rusty_catalog::quote_ident(user));
        } else if unquoted == "pg_temp" {
            if let Some(namespace) = temp_namespace {
                entries.push(namespace.to_owned());
            }
        } else if rusty_catalog::Ident::parse(&raw).is_ok() {
            entries.push(raw);
        }
    }
    entries
}

/// Resolves a relation name against a catalog using its current search path.
fn relation_oid_in_catalog(catalog: &Catalog, name: &str) -> Option<u32> {
    let object = parse_sequence_name(name);
    match object.parts.as_slice() {
        [relation] => {
            let relation_name = rusty_catalog::quote_ident(&relation.value);
            catalog
                .relation(&relation_name)
                .ok()
                .map(|relation| relation.oid.value())
        }
        [namespace, relation] => {
            let namespace_name = rusty_catalog::quote_ident(&namespace.value);
            let relation_name = rusty_catalog::quote_ident(&relation.value);
            let namespace = catalog.namespace(&namespace_name).ok()?;
            catalog
                .relation_in(namespace.oid, &relation_name)
                .ok()
                .map(|relation| relation.oid.value())
        }
        _ => None,
    }
}

/// Parses a `regclass`-style relation name string into an [`ObjectName`].
///
/// Unquoted parts are folded to lower case and surrounding whitespace is
/// ignored; double-quoted parts are kept verbatim, with `""` standing for a
/// literal quote.
fn parse_sequence_name(text: &str) -> ObjectName {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut chars = text.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            quoted = true;
            was_quoted = true;
        } else if ch == '.' {
            let value = if was_quoted {
                std::mem::take(&mut current)
            } else {
                std::mem::take(&mut current).trim().to_ascii_lowercase()
            };
            parts.push(rusty_sql::ast::Ident {
                value,
                quoted: was_quoted,
                span: rusty_sql::Span::default(),
            });
            was_quoted = false;
        } else {
            current.push(ch);
        }
    }
    let value = if was_quoted {
        current
    } else {
        current.trim().to_ascii_lowercase()
    };
    parts.push(rusty_sql::ast::Ident {
        value,
        quoted: was_quoted,
        span: rusty_sql::Span::default(),
    });
    ObjectName {
        parts,
        span: rusty_sql::Span::default(),
    }
}

/// Extracts a sequence reference from a constant argument expression.
fn sequence_target_from_expr(expr: &Expr) -> Option<SequenceTarget> {
    match &expr.kind {
        ExprKind::Literal(Literal::String(text)) => {
            let trimmed = text.trim();
            match trimmed.parse::<u32>() {
                Ok(oid) => Some(SequenceTarget::Oid(oid)),
                Err(_) => Some(SequenceTarget::Name(text.clone())),
            }
        }
        ExprKind::Literal(Literal::Number(text)) => {
            text.trim().parse::<u32>().ok().map(SequenceTarget::Oid)
        }
        ExprKind::Cast { expr: inner, .. } | ExprKind::Nested(inner) => {
            sequence_target_from_expr(inner)
        }
        _ => None,
    }
}

/// Whether a select statement contains a sequence function call.
pub(crate) fn select_uses_sequence_function(select: &SelectStmt) -> bool {
    select_query_uses_sequence(select)
}

/// Whether a query or its CTEs contain a sequence function call.
fn select_query_uses_sequence(select: &SelectStmt) -> bool {
    select
        .with
        .as_ref()
        .is_some_and(with_uses_sequence)
        || select_body_uses_sequence(&select.body)
        || select
            .order_by
            .iter()
            .any(|item| expr_uses_sequence_function(&item.expr))
        || select
            .limit
            .as_ref()
            .is_some_and(expr_uses_sequence_function)
        || select
            .offset
            .as_ref()
            .is_some_and(expr_uses_sequence_function)
        || select
            .fetch
            .as_ref()
            .and_then(|fetch| fetch.count.as_ref())
            .is_some_and(expr_uses_sequence_function)
}

/// Whether a `WITH` clause contains a sequence function call.
fn with_uses_sequence(with: &rusty_sql::ast::WithClause) -> bool {
    with.ctes.iter().any(|cte| match cte.query.as_ref() {
        Statement::Select(select) => select_query_uses_sequence(select),
        other => statement_uses_sequence_function(other),
    })
}

/// Whether a statement in a subquery contains a sequence function call.
fn statement_uses_sequence_function(statement: &Statement) -> bool {
    match statement {
        Statement::Select(select) => select_query_uses_sequence(select),
        _ => false,
    }
}

/// Whether a query body contains a sequence function call.
fn select_body_uses_sequence(body: &SelectBody) -> bool {
    match body {
        SelectBody::Simple(simple) => {
            simple.targets.iter().any(|target| match &target.kind {
                rusty_sql::ast::SelectItemKind::Expr(expr) => expr_uses_sequence_function(expr),
                rusty_sql::ast::SelectItemKind::Wildcard { .. } => false,
            }) || simple
                .from
                .iter()
                .any(from_item_uses_sequence)
            || simple
                .selection
                .as_ref()
                .is_some_and(expr_uses_sequence_function)
            || simple
                .group_by
                .iter()
                .any(group_by_uses_sequence)
            || simple
                .having
                .as_ref()
                .is_some_and(expr_uses_sequence_function)
            || simple
                .window
                .iter()
                .any(|window| window_spec_uses_sequence(&window.spec))
        }
        SelectBody::SetOp(set_op) => {
            select_body_uses_sequence(&set_op.left) || select_body_uses_sequence(&set_op.right)
        }
        SelectBody::Nested(select) => select_query_uses_sequence(select),
        SelectBody::Values { rows, .. } => rows
            .iter()
            .any(|row| row.iter().any(expr_uses_sequence_function)),
    }
}

/// Whether a `GROUP BY` item contains a sequence function call.
fn group_by_uses_sequence(item: &rusty_sql::ast::GroupByItem) -> bool {
    match &item.kind {
        rusty_sql::ast::GroupByItemKind::Expr(expr) => expr_uses_sequence_function(expr),
        rusty_sql::ast::GroupByItemKind::GroupingSets(items)
        | rusty_sql::ast::GroupByItemKind::Rollup(items)
        | rusty_sql::ast::GroupByItemKind::Cube(items) => items.iter().any(group_by_uses_sequence),
        rusty_sql::ast::GroupByItemKind::Empty => false,
    }
}

/// Whether a window specification contains a sequence function call.
fn window_spec_uses_sequence(window: &rusty_sql::ast::WindowSpec) -> bool {
    window
        .partition_by
        .iter()
        .any(expr_uses_sequence_function)
        || window
            .order_by
            .iter()
            .any(|item| expr_uses_sequence_function(&item.expr))
}

/// Whether a `FROM` item contains a sequence function call.
fn from_item_uses_sequence(item: &rusty_sql::ast::FromItem) -> bool {
    from_relation_uses_sequence(&item.relation)
        || item.joins.iter().any(|join| {
            from_relation_uses_sequence(&join.relation)
                || match &join.constraint {
                    rusty_sql::ast::JoinConstraint::On(condition) => {
                        expr_uses_sequence_function(condition)
                    }
                    rusty_sql::ast::JoinConstraint::None
                    | rusty_sql::ast::JoinConstraint::Using(_) => false,
                }
        })
}

/// Whether a `FROM` relation contains a sequence function call.
fn from_relation_uses_sequence(relation: &FromRelation) -> bool {
    match relation {
        FromRelation::Table { .. } => false,
        FromRelation::Subquery { query, .. } => select_query_uses_sequence(query),
        FromRelation::Function { call, .. } => expr_uses_sequence_function(call),
        FromRelation::TableSample {
            relation,
            percent,
            repeatable,
            ..
        } => {
            from_relation_uses_sequence(relation)
                || expr_uses_sequence_function(percent)
                || repeatable
                    .as_ref()
                    .is_some_and(|expr| expr_uses_sequence_function(expr))
        }
        FromRelation::RowsFrom { functions, .. } => {
            functions.iter().any(expr_uses_sequence_function)
        }
        FromRelation::Join { item, .. } => from_item_uses_sequence(item),
    }
}

/// Whether an expression contains a sequence function call.
fn expr_uses_sequence_function(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function(call) => {
            let name = call
                .name
                .parts
                .last()
                .map(|ident| ident.value.to_ascii_lowercase())
                .unwrap_or_default();
            is_sequence_function(&name)
                || call.args.iter().any(|arg| {
                    let rusty_sql::ast::FunctionArg::Expr(expr) = arg;
                    expr_uses_sequence_function(expr)
                })
                || call
                    .order_by
                    .iter()
                    .any(|item| expr_uses_sequence_function(&item.expr))
                || call
                    .within_group
                    .iter()
                    .any(|item| expr_uses_sequence_function(&item.expr))
                || call
                    .filter
                    .as_ref()
                    .is_some_and(|filter| expr_uses_sequence_function(filter))
                || call.over.as_ref().is_some_and(|over| match over.as_ref() {
                    rusty_sql::ast::WindowRef::Named(_) => false,
                    rusty_sql::ast::WindowRef::Spec(spec) => window_spec_uses_sequence(spec),
                })
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::FieldAccess { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Nested(inner) => expr_uses_sequence_function(inner),
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            expr_uses_sequence_function(left) || expr_uses_sequence_function(right)
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            expr_uses_sequence_function(inner)
                || expr_uses_sequence_function(low)
                || expr_uses_sequence_function(high)
        }
        ExprKind::InList { expr: inner, list, .. } => {
            expr_uses_sequence_function(inner)
                || list.iter().any(expr_uses_sequence_function)
        }
        ExprKind::InSubquery {
            expr: inner,
            subquery,
            ..
        } => expr_uses_sequence_function(inner) || select_query_uses_sequence(subquery),
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            expr_uses_sequence_function(inner)
                || expr_uses_sequence_function(pattern)
                || escape
                    .as_ref()
                    .is_some_and(|escape| expr_uses_sequence_function(escape))
        }
        ExprKind::Case(case) => {
            case.operand
                .as_ref()
                .is_some_and(|operand| expr_uses_sequence_function(operand))
                || case.whens.iter().any(|when| {
                    expr_uses_sequence_function(&when.condition)
                        || expr_uses_sequence_function(&when.result)
                })
                || case
                    .else_result
                    .as_ref()
                    .is_some_and(|otherwise| expr_uses_sequence_function(otherwise))
        }
        ExprKind::Subscript {
            expr: inner,
            lower,
            upper,
            ..
        } => {
            expr_uses_sequence_function(inner)
                || lower
                    .as_ref()
                    .is_some_and(|expr| expr_uses_sequence_function(expr))
                || upper
                    .as_ref()
                    .is_some_and(|expr| expr_uses_sequence_function(expr))
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => items.iter().any(expr_uses_sequence_function),
        ExprKind::ArraySubquery(subquery)
        | ExprKind::Subquery(subquery)
        | ExprKind::Exists(subquery) => select_query_uses_sequence(subquery),
        ExprKind::AnyAll(anyall) => {
            expr_uses_sequence_function(&anyall.left)
                || match &anyall.right {
                    rusty_sql::ast::AnyAllRight::Array(expr) => expr_uses_sequence_function(expr),
                    rusty_sql::ast::AnyAllRight::Subquery(select) => {
                        select_query_uses_sequence(select)
                    }
                }
        }
        ExprKind::Interval(interval) => interval
            .precision
            .as_ref()
            .is_some_and(|precision| expr_uses_sequence_function(precision)),
        ExprKind::JsonFunction(function) => {
            expr_uses_sequence_function(&function.context)
                || expr_uses_sequence_function(&function.path)
        }
        ExprKind::JsonTable(table) => {
            expr_uses_sequence_function(&table.context)
                || expr_uses_sequence_function(&table.path)
                || table.columns.iter().any(|column| {
                    column
                        .path
                        .as_ref()
                        .is_some_and(|path| expr_uses_sequence_function(path))
                })
        }
        _ => false,
    }
}

/// Returns whether `policy` applies to `command`.
fn policy_matches_command(policy: &PolicyMeta, command: RlsCommand) -> bool {
    policy.command.eq_ignore_ascii_case("ALL")
        || policy.command.eq_ignore_ascii_case(command.as_str())
}

/// Returns whether a policy applies to the current role's effective roles.
fn policy_applies_to_roles(policy: &PolicyMeta, role_names: &BTreeSet<String>) -> bool {
    if policy.roles.is_empty() {
        return true;
    }
    policy.roles.iter().any(|role| {
        role.eq_ignore_ascii_case("public")
            || role_names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(role))
    })
}

/// The `42501` error reported when a new row violates row-level security.
fn rls_violation(relation_name: &str) -> DbError {
    DbError::new(
        "42501",
        format!(
            "new row violates row-level security policy for table \"{relation_name}\""
        ),
    )
}

/// Evaluates a row-level security predicate, treating NULL and non-boolean
/// values as not matching.
fn eval_rls_predicate(
    expression: &str,
    rls: &RlsRelation,
    row: &[Datum],
) -> Result<bool, DbError> {
    let mut values = row.to_vec();
    if values.len() < rls.columns.len() {
        values.resize(rls.columns.len(), Datum::Null);
    }
    let value = eval_row_expr_as(expression, &rls.columns, &values, &rls.current_user)?;
    Ok(matches!(value, Datum::Bool(true)))
}

/// Evaluates a policy's `USING` expression against one row.
fn rls_policy_using(rls: &RlsRelation, policy: &PolicyMeta, row: &[Datum]) -> Result<bool, DbError> {
    match policy.qual.as_deref() {
        Some(expression) => eval_rls_predicate(expression, rls, row),
        None => Ok(true),
    }
}

/// Evaluates a policy's effective `WITH CHECK` expression against one row.
///
/// `ALL` and `UPDATE` policies fall back to their `USING` expression when no
/// `WITH CHECK` expression was declared.
fn rls_policy_with_check(
    rls: &RlsRelation,
    policy: &PolicyMeta,
    row: &[Datum],
) -> Result<bool, DbError> {
    let expression = policy.with_check.as_deref().or_else(|| {
        if policy.command.eq_ignore_ascii_case("INSERT") {
            None
        } else {
            policy.qual.as_deref()
        }
    });
    match expression {
        Some(expression) => eval_rls_predicate(expression, rls, row),
        None => Ok(true),
    }
}

/// Validates a new or updated row against the relation's `WITH CHECK`
/// policies from a prebuilt RLS metadata map.
fn check_rls_with_check_row(
    metadata: &BTreeMap<u32, RlsRelation>,
    oid: Oid,
    row: &[Datum],
    command: RlsCommand,
) -> Result<(), DbError> {
    let Some(rls) = metadata.get(&oid.value()) else {
        return Ok(());
    };
    let mut permissive = false;
    let mut any_permissive = false;
    for policy in &rls.policies {
        if !policy_matches_command(policy, command) {
            continue;
        }
        if !policy.permissive {
            continue;
        }
        any_permissive = true;
        if rls_policy_with_check(rls, policy, row)? {
            permissive = true;
            break;
        }
    }
    if !any_permissive || !permissive {
        return Err(rls_violation(&rls.name));
    }
    for policy in &rls.policies {
        if !policy_matches_command(policy, command) || policy.permissive {
            continue;
        }
        if !rls_policy_with_check(rls, policy, row)? {
            return Err(rls_violation(&rls.name));
        }
    }
    Ok(())
}

/// Returns whether `row` is visible for `command` under the relation's
/// permissive and restrictive policies.
fn rls_row_visible(
    rls: &RlsRelation,
    row: &[Datum],
    command: RlsCommand,
) -> Result<bool, DbError> {
    let mut has_permissive = false;
    let mut permissive_match = false;
    for policy in &rls.policies {
        if !policy.permissive || !policy_matches_command(policy, command) {
            continue;
        }
        has_permissive = true;
        if rls_policy_using(rls, policy, row)? {
            permissive_match = true;
            break;
        }
    }
    if !has_permissive || !permissive_match {
        return Ok(false);
    }
    for policy in &rls.policies {
        if policy.permissive || !policy_matches_command(policy, command) {
            continue;
        }
        if !rls_policy_using(rls, policy, row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Evaluates one SQL expression over a stored row.
fn eval_row_expr(text: &str, names: &[String], values: &[Datum]) -> Result<Datum, DbError> {
    eval_row_expr_as(text, names, values, "postgres")
}

/// Evaluates one SQL expression over a stored row under `user`.
fn eval_row_expr_as(
    text: &str,
    names: &[String],
    values: &[Datum],
    user: &str,
) -> Result<Datum, DbError> {
    let mut rewritten = parse_row_expression(text)?;
    substitute_row_columns(&mut rewritten, names, values);
    let state = SessionState::new(
        GucMap::with_defaults(),
        user.to_owned(),
        "postgres".to_owned(),
        0,
        0,
    );
    crate::exec::eval_expr(&state, &rewritten).map(|value| value.datum)
}

/// Parses a standalone SQL expression by wrapping it in a `SELECT`.
fn parse_row_expression(text: &str) -> Result<Expr, DbError> {
    let statements = rusty_sql::parse_sql(&format!("SELECT {text}")).map_err(|error| {
        DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\": {}", error.message),
        )
    })?;
    let Some(Statement::Select(select)) = statements.first() else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    let SelectBody::Simple(simple) = &select.body else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    let Some(item) = simple.targets.first() else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    let rusty_sql::ast::SelectItemKind::Expr(expr) = &item.kind else {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid expression \"{text}\""),
        ));
    };
    Ok(expr.clone())
}

/// Evaluates a trigger `WHEN` condition over optional `OLD` and `NEW` rows.
fn eval_trigger_when(
    text: &str,
    names: &[String],
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<Datum, DbError> {
    let mut rewritten = parse_row_expression(text)?;
    substitute_trigger_when_columns(&mut rewritten, names, old, new)?;
    let state = SessionState::new(
        GucMap::with_defaults(),
        "postgres".to_owned(),
        "postgres".to_owned(),
        0,
        0,
    );
    crate::exec::eval_expr(&state, &rewritten).map(|value| value.datum)
}

/// Replaces `OLD.col`/`NEW.col` references in a trigger `WHEN` expression with
/// literals from the trigger's row values.
fn substitute_trigger_when_columns(
    expr: &mut Expr,
    names: &[String],
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<(), DbError> {
    match &mut expr.kind {
        ExprKind::ColumnRef(reference) => {
            let parts: Vec<String> = reference
                .parts
                .iter()
                .map(|part| part.value.clone())
                .collect();
            let (row, qualifier) = if parts.len() >= 2
                && parts[0].eq_ignore_ascii_case("new")
            {
                (new, Some("new"))
            } else if parts.len() >= 2 && parts[0].eq_ignore_ascii_case("old") {
                (old, Some("old"))
            } else if parts.len() == 1 {
                (new.or(old), None)
            } else {
                (None, None)
            };
            if let Some(qualifier) = qualifier
                && row.is_none()
            {
                return Err(DbError::new(
                    "55000",
                    format!("record \"{qualifier}\" is not assigned yet"),
                ));
            }
            if let Some(values) = row {
                let column = parts.last().map(String::as_str).unwrap_or_default();
                let Some(position) = names.iter().position(|name| name == column) else {
                    return Err(DbError::new(
                        "42703",
                        format!("column \"{column}\" does not exist"),
                    ));
                };
                let value = values.get(position).cloned().unwrap_or(Datum::Null);
                expr.kind = datum_expr(&value).kind;
            } else {
                return Err(DbError::new(
                    "42703",
                    format!(
                        "column \"{}\" does not exist",
                        parts.last().map(String::as_str).unwrap_or_default()
                    ),
                ));
            }
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Nested(inner)
        | ExprKind::FieldAccess { expr: inner, .. }
        | ExprKind::Subscript { expr: inner, .. } => {
            substitute_trigger_when_columns(inner, names, old, new)?;
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            substitute_trigger_when_columns(left, names, old, new)?;
            substitute_trigger_when_columns(right, names, old, new)?;
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            substitute_trigger_when_columns(inner, names, old, new)?;
            substitute_trigger_when_columns(low, names, old, new)?;
            substitute_trigger_when_columns(high, names, old, new)?;
        }
        ExprKind::InList {
            expr: inner, list, ..
        } => {
            substitute_trigger_when_columns(inner, names, old, new)?;
            for item in list {
                substitute_trigger_when_columns(item, names, old, new)?;
            }
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            substitute_trigger_when_columns(inner, names, old, new)?;
            substitute_trigger_when_columns(pattern, names, old, new)?;
            if let Some(escape) = escape {
                substitute_trigger_when_columns(escape, names, old, new)?;
            }
        }
        ExprKind::Function(call) => {
            for arg in &mut call.args {
                let rusty_sql::ast::FunctionArg::Expr(argument) = arg;
                substitute_trigger_when_columns(argument, names, old, new)?;
            }
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => {
            for item in items {
                substitute_trigger_when_columns(item, names, old, new)?;
            }
        }
        ExprKind::Case(case) => {
            if let Some(operand) = &mut case.operand {
                substitute_trigger_when_columns(operand, names, old, new)?;
            }
            for clause in &mut case.whens {
                substitute_trigger_when_columns(&mut clause.condition, names, old, new)?;
                substitute_trigger_when_columns(&mut clause.result, names, old, new)?;
            }
            if let Some(else_result) = &mut case.else_result {
                substitute_trigger_when_columns(else_result, names, old, new)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Replaces column references in `expr` with literals from `values`.
fn substitute_row_columns(expr: &mut Expr, names: &[String], values: &[Datum]) {
    match &mut expr.kind {
        ExprKind::ColumnRef(reference) => {
            if let Some(part) = reference.parts.last()
                && let Some(position) = names.iter().position(|name| *name == part.value)
            {
                let value = values.get(position).cloned().unwrap_or(Datum::Null);
                expr.kind = datum_expr(&value).kind;
            }
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Nested(inner)
        | ExprKind::FieldAccess { expr: inner, .. }
        | ExprKind::Subscript { expr: inner, .. } => {
            substitute_row_columns(inner, names, values);
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            substitute_row_columns(left, names, values);
            substitute_row_columns(right, names, values);
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            substitute_row_columns(inner, names, values);
            substitute_row_columns(low, names, values);
            substitute_row_columns(high, names, values);
        }
        ExprKind::InList {
            expr: inner, list, ..
        } => {
            substitute_row_columns(inner, names, values);
            for item in list {
                substitute_row_columns(item, names, values);
            }
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            substitute_row_columns(inner, names, values);
            substitute_row_columns(pattern, names, values);
            if let Some(escape) = escape {
                substitute_row_columns(escape, names, values);
            }
        }
        ExprKind::Function(call) => {
            for arg in &mut call.args {
                let rusty_sql::ast::FunctionArg::Expr(argument) = arg;
                substitute_row_columns(argument, names, values);
            }
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => {
            for item in items {
                substitute_row_columns(item, names, values);
            }
        }
        _ => {}
    }
}

/// Builds a literal expression for a datum.
fn datum_expr(value: &Datum) -> Expr {
    use rusty_sql::ast::Literal;
    let literal = match value {
        Datum::Null => Literal::Null,
        Datum::Bool(flag) => Literal::Boolean(*flag),
        Datum::Int2(number) => Literal::Number(number.to_string()),
        Datum::Int4(number) => Literal::Number(number.to_string()),
        Datum::Int8(number) => Literal::Number(number.to_string()),
        Datum::Oid(number) => Literal::Number(number.to_string()),
        Datum::Float4(number) => Literal::Number(number.to_string()),
        Datum::Float8(number) => Literal::Number(number.to_string()),
        Datum::Numeric(number) => Literal::Number(number.to_string()),
        Datum::Text(text) => Literal::String(text.clone()),
        other => Literal::String(other.to_string()),
    };
    Expr {
        kind: ExprKind::Literal(literal),
        span: rusty_sql::Span::default(),
    }
}

/// Encodes a heap tuple identifier as the executor's opaque 64-bit value.
fn encode_heap_tid(tid: Tid) -> u64 {
    (u64::from(tid.block()) << 16) | u64::from(tid.offset())
}

/// Encodes a columnar row identifier as the executor's opaque 64-bit value.
fn encode_row_id(id: RowId) -> u64 {
    (id.part << 32) | u64::from(id.row)
}

/// The strongest relation lock a statement needs.
fn statement_lock_mode(statement: &Statement) -> Option<TxnLockMode> {
    match statement {
        Statement::Select(select) => Some(if statement_has_data_modifying_ctes(statement) {
            TxnLockMode::RowExclusive
        } else if select.locking.is_empty() {
            TxnLockMode::AccessShare
        } else {
            TxnLockMode::RowShare
        }),
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            Some(TxnLockMode::RowExclusive)
        }
        Statement::Call(_) => Some(TxnLockMode::RowExclusive),
        Statement::CreateIndex(_) => Some(TxnLockMode::Share),
        Statement::Drop(_)
        | Statement::AlterTable(_)
        | Statement::AlterSchema(_)
        | Statement::AlterSequence(_)
        | Statement::AlterType(_)
        | Statement::AlterDomain(_)
        | Statement::AlterDatabase(_)
        | Statement::AlterRole(_)
        | Statement::AlterPolicy(_)
        | Statement::Truncate(_)
        | Statement::CreateSchema(_)
        | Statement::CreateSequence(_)
        | Statement::CreateType(_)
        | Statement::CreateDomain(_)
        | Statement::CreateFunction(_)
        | Statement::CreateLanguage(_)
        | Statement::CreateTablespace(_)
        | Statement::AlterTablespace(_)
        | Statement::CreateCast(_)
        | Statement::CreateAggregate(_)
        | Statement::CreateEventTrigger(_)
        | Statement::AlterEventTrigger(_)
        | Statement::CreateOperator(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateConversion(_)
        | Statement::CreateAccessMethod(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignTable(_)
        | Statement::ImportForeignSchema(_)
        | Statement::CreateDatabase(_)
        | Statement::CreateRole(_)
        | Statement::CreateTrigger(_)
        | Statement::CreatePolicy(_)
        | Statement::CreateView(_)
        | Statement::CreateTableAs(_)
        | Statement::CreateMaterializedView(_)
        | Statement::RefreshMaterializedView(_) => Some(TxnLockMode::AccessExclusive),
        Statement::Reindex(_) => Some(TxnLockMode::AccessExclusive),
        Statement::Vacuum(_) | Statement::Analyze(_) => Some(TxnLockMode::ShareUpdateExclusive),
        Statement::Cluster(_) => Some(TxnLockMode::AccessExclusive),
        Statement::Copy(copy) => Some(match copy.direction {
            rusty_sql::ast::CopyDirection::From => TxnLockMode::RowExclusive,
            rusty_sql::ast::CopyDirection::To => TxnLockMode::AccessShare,
        }),
        Statement::Comment(_) => Some(TxnLockMode::AccessShare),
        Statement::SecurityLabel(_) => Some(TxnLockMode::AccessShare),
        Statement::Lock(lock) => Some(match lock.mode {
            Some(rusty_sql::ast::LockTableMode::AccessShare) => TxnLockMode::AccessShare,
            Some(rusty_sql::ast::LockTableMode::RowShare) => TxnLockMode::RowShare,
            Some(rusty_sql::ast::LockTableMode::RowExclusive) => TxnLockMode::RowExclusive,
            Some(rusty_sql::ast::LockTableMode::ShareUpdateExclusive) => {
                TxnLockMode::ShareUpdateExclusive
            }
            Some(rusty_sql::ast::LockTableMode::Share) => TxnLockMode::Share,
            Some(rusty_sql::ast::LockTableMode::ShareRowExclusive) => TxnLockMode::ShareRowExclusive,
            Some(rusty_sql::ast::LockTableMode::Exclusive) => TxnLockMode::Exclusive,
            Some(rusty_sql::ast::LockTableMode::AccessExclusive) | None => {
                TxnLockMode::AccessExclusive
            }
        }),
        _ => None,
    }
}

/// Returns whether `statement` is an `INSERT`, `UPDATE`, `DELETE` or `MERGE`.
fn is_data_modifying_statement(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
    )
}

/// Returns the leading `WITH` clause of a query or data-modifying statement.
fn statement_with_clause(statement: &Statement) -> Option<&WithClause> {
    match statement {
        Statement::Select(select) => select.with.as_ref(),
        Statement::Insert(insert) => insert.with.as_ref(),
        Statement::Update(update) => update.with.as_ref(),
        Statement::Delete(delete) => delete.with.as_ref(),
        Statement::Merge(merge) => merge.with.as_ref(),
        _ => None,
    }
}

/// Returns the leading `WITH` clause of a query or data-modifying statement.
fn statement_with_clause_mut(statement: &mut Statement) -> Option<&mut WithClause> {
    match statement {
        Statement::Select(select) => select.with.as_mut(),
        Statement::Insert(insert) => insert.with.as_mut(),
        Statement::Update(update) => update.with.as_mut(),
        Statement::Delete(delete) => delete.with.as_mut(),
        Statement::Merge(merge) => merge.with.as_mut(),
        _ => None,
    }
}

/// Attaches a leading `WITH` clause to a query or data-modifying statement.
fn set_statement_with_clause(statement: &mut Statement, with: WithClause) {
    match statement {
        Statement::Select(select) => select.with = Some(with),
        Statement::Insert(insert) => insert.with = Some(with),
        Statement::Update(update) => update.with = Some(with),
        Statement::Delete(delete) => delete.with = Some(with),
        Statement::Merge(merge) => merge.with = Some(with),
        _ => {}
    }
}

/// Returns whether any CTE body of `statement` is data-modifying.
fn statement_has_data_modifying_ctes(statement: &Statement) -> bool {
    statement_with_clause(statement).is_some_and(|with| {
        with.ctes
            .iter()
            .any(|cte| is_data_modifying_statement(&cte.query))
    })
}

/// Returns the `RETURNING` items of a data-modifying statement.
fn dml_returning(statement: &Statement) -> Option<&[SelectItem]> {
    match statement {
        Statement::Insert(insert) => Some(&insert.returning),
        Statement::Update(update) => Some(&update.returning),
        Statement::Delete(delete) => Some(&delete.returning),
        Statement::Merge(merge) => Some(&merge.returning),
        _ => None,
    }
}

/// Prepends the already processed CTEs to a data-modifying CTE statement so it
/// can reference them in its own body.
fn attach_prior_ctes(statement: &mut Statement, prior: &[CommonTableExpr], recursive: bool) {
    if prior.is_empty() {
        return;
    }
    if let Some(with) = statement_with_clause_mut(statement) {
        let existing: BTreeSet<String> = with
            .ctes
            .iter()
            .map(|cte| cte.name.value.clone())
            .collect();
        let mut combined: Vec<CommonTableExpr> = prior
            .iter()
            .filter(|cte| !existing.contains(&cte.name.value))
            .cloned()
            .collect();
        combined.append(&mut with.ctes);
        with.ctes = combined;
        with.recursive = with.recursive || recursive;
    } else {
        set_statement_with_clause(
            statement,
            WithClause {
                recursive,
                ctes: prior.to_vec(),
                span: rusty_sql::Span::default(),
            },
        );
    }
}

/// Returns whether `name` is an unqualified reference to `ident`.
fn object_name_is_unqualified(name: &ObjectName, ident: &str) -> bool {
    name.parts.len() == 1 && name.parts[0].value == ident
}

/// Builds a cast expression to the named type.
fn cast_expr(expr: Expr, type_name: &str) -> Expr {
    let span = rusty_sql::Span::default();
    Expr {
        kind: ExprKind::Cast {
            expr: Box::new(expr),
            type_name: TypeName {
                words: type_name
                    .split_whitespace()
                    .map(|word| word.to_ascii_lowercase())
                    .collect(),
                modifiers: Vec::new(),
                array_dims: Vec::new(),
                span,
            },
        },
        span,
    }
}

/// Builds a zero-row `SELECT` with the given typed target list.
fn empty_cte_select(targets: Vec<SelectItem>, span: rusty_sql::Span) -> SelectStmt {
    SelectStmt {
        with: None,
        body: SelectBody::Simple(Box::new(SimpleSelect {
            distinct: None,
            targets,
            into: None,
            from: Vec::new(),
            selection: Some(Expr {
                kind: ExprKind::Literal(Literal::Boolean(false)),
                span,
            }),
            group_by: Vec::new(),
            having: None,
            window: Vec::new(),
            span,
        })),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        fetch: None,
        locking: Vec::new(),
        span,
    }
}

/// Collects relation names referenced anywhere in `statement`.
fn collect_statement_relations(statement: &Statement, out: &mut Vec<ObjectName>) {
    collect_statement_relations_impl(statement, out, true);
}

/// Collects relation names referenced in `statement`.
///
/// When `include_with` is false the statement's own leading `WITH` clause is
/// skipped, which is used to inspect only the main query of a statement.
fn collect_statement_relations_impl(
    statement: &Statement,
    out: &mut Vec<ObjectName>,
    include_with: bool,
) {
    let collect_with = |with: &Option<WithClause>, out: &mut Vec<ObjectName>| {
        if include_with && let Some(with) = with {
            for cte in &with.ctes {
                collect_statement_relations_impl(&cte.query, out, true);
            }
        }
    };
    match statement {
        Statement::Select(select) => {
            collect_with(&select.with, out);
            collect_body_relations(&select.body, out);
        }
        Statement::Insert(insert) => {
            collect_with(&insert.with, out);
            match &insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            collect_expr_relations(expr, out);
                        }
                    }
                }
                InsertSource::Select(select) => {
                    for cte in select.with.iter().flat_map(|with| &with.ctes) {
                        collect_statement_relations_impl(&cte.query, out, true);
                    }
                    collect_body_relations(&select.body, out);
                }
                InsertSource::DefaultValues => {}
            }
            if let Some(conflict) = &insert.on_conflict {
                if let Some(expr) = &conflict.target_where {
                    collect_expr_relations(expr, out);
                }
                if let rusty_sql::ast::ConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                } = &conflict.action
                {
                    for assignment in assignments {
                        collect_expr_relations(&assignment.value, out);
                    }
                    if let Some(expr) = where_clause {
                        collect_expr_relations(expr, out);
                    }
                }
            }
            for item in &insert.returning {
                if let SelectItemKind::Expr(expr) = &item.kind {
                    collect_expr_relations(expr, out);
                }
            }
        }
        Statement::Update(update) => {
            collect_with(&update.with, out);
            collect_from_items(&update.from, out);
            for assignment in &update.assignments {
                collect_expr_relations(&assignment.value, out);
            }
            if let Some(selection) = &update.selection {
                collect_expr_relations(selection, out);
            }
            for item in &update.returning {
                if let SelectItemKind::Expr(expr) = &item.kind {
                    collect_expr_relations(expr, out);
                }
            }
        }
        Statement::Delete(delete) => {
            collect_with(&delete.with, out);
            collect_from_items(&delete.using, out);
            if let Some(selection) = &delete.selection {
                collect_expr_relations(selection, out);
            }
            for item in &delete.returning {
                if let SelectItemKind::Expr(expr) = &item.kind {
                    collect_expr_relations(expr, out);
                }
            }
        }
        Statement::Merge(merge) => {
            collect_with(&merge.with, out);
            collect_from_relation(&merge.source, out);
            collect_expr_relations(&merge.on, out);
            for when in &merge.whens {
                if let Some(condition) = &when.condition {
                    collect_expr_relations(condition, out);
                }
                match &when.action {
                    rusty_sql::ast::MergeAction::Update { assignments } => {
                        for assignment in assignments {
                            collect_expr_relations(&assignment.value, out);
                        }
                    }
                    rusty_sql::ast::MergeAction::Insert { values, .. } => {
                        for value in values {
                            collect_expr_relations(value, out);
                        }
                    }
                    rusty_sql::ast::MergeAction::Delete
                    | rusty_sql::ast::MergeAction::DoNothing => {}
                }
            }
            for item in &merge.returning {
                if let SelectItemKind::Expr(expr) = &item.kind {
                    collect_expr_relations(expr, out);
                }
            }
        }
        Statement::Explain(explain) => {
            collect_statement_relations_impl(&explain.statement, out, true);
        }
        _ => {}
    }
}

/// Collects target tables written by a data-modifying statement.
fn collect_dml_target_relations(statement: &Statement, out: &mut Vec<ObjectName>) {
    match statement {
        Statement::Insert(insert) => out.push(insert.table.clone()),
        Statement::Update(update) => out.push(update.table.clone()),
        Statement::Delete(delete) => out.push(delete.table.clone()),
        Statement::Merge(merge) => out.push(merge.target.clone()),
        _ => {}
    }
}

fn collect_select_relations(select: &SelectStmt, out: &mut Vec<ObjectName>) {
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            if let Statement::Select(select) = cte.query.as_ref() {
                collect_select_relations(select, out);
            }
        }
    }
    collect_body_relations(&select.body, out);
}

fn collect_body_relations(body: &SelectBody, out: &mut Vec<ObjectName>) {
    match body {
        SelectBody::Simple(simple) => {
            collect_from_items(&simple.from, out);
            for item in &simple.targets {
                if let rusty_sql::ast::SelectItemKind::Expr(expr) = &item.kind {
                    collect_expr_relations(expr, out);
                }
            }
            if let Some(selection) = &simple.selection {
                collect_expr_relations(selection, out);
            }
            for group in &simple.group_by {
                if let rusty_sql::ast::GroupByItemKind::Expr(expr) = &group.kind {
                    collect_expr_relations(expr, out);
                }
            }
            if let Some(having) = &simple.having {
                collect_expr_relations(having, out);
            }
        }
        SelectBody::SetOp(set) => {
            collect_body_relations(&set.left, out);
            collect_body_relations(&set.right, out);
        }
        SelectBody::Nested(select) => collect_select_relations(select, out),
        SelectBody::Values { rows, .. } => {
            for row in rows {
                for expr in row {
                    collect_expr_relations(expr, out);
                }
            }
        }
    }
}

fn collect_from_items(items: &[FromItem], out: &mut Vec<ObjectName>) {
    for item in items {
        collect_from_relation(&item.relation, out);
        for join in &item.joins {
            collect_from_relation(&join.relation, out);
            if let rusty_sql::ast::JoinConstraint::On(expr) = &join.constraint {
                collect_expr_relations(expr, out);
            }
        }
    }
}

fn collect_from_relation(relation: &FromRelation, out: &mut Vec<ObjectName>) {
    match relation {
        FromRelation::Table { name, .. } => out.push(name.clone()),
        FromRelation::Subquery { query, .. } => collect_select_relations(query, out),
        FromRelation::Function { call, .. } => collect_expr_relations(call, out),
        FromRelation::TableSample { relation, .. } => collect_from_relation(relation, out),
        FromRelation::RowsFrom { functions, .. } => {
            for call in functions {
                collect_expr_relations(call, out);
            }
        }
        FromRelation::Join { item, .. } => {
            collect_from_relation(&item.relation, out);
            for join in &item.joins {
                collect_from_relation(&join.relation, out);
            }
        }
    }
}

fn collect_expr_relations(expr: &Expr, out: &mut Vec<ObjectName>) {
    match &expr.kind {
        ExprKind::Subquery(select) | ExprKind::Exists(select) | ExprKind::ArraySubquery(select) => {
            collect_select_relations(select, out)
        }
        ExprKind::InSubquery { expr, subquery, .. } => {
            collect_expr_relations(expr, out);
            collect_select_relations(subquery, out);
        }
        ExprKind::Binary { left, right, .. } => {
            collect_expr_relations(left, out);
            collect_expr_relations(right, out);
        }
        ExprKind::Unary { expr, .. } => collect_expr_relations(expr, out),
        ExprKind::Function(call) => {
            for arg in &call.args {
                let rusty_sql::ast::FunctionArg::Expr(expr) = arg;
                collect_expr_relations(expr, out);
            }
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Array(items) => {
            for item in items {
                collect_expr_relations(item, out);
            }
        }
        ExprKind::Cast { expr, .. } => collect_expr_relations(expr, out),
        ExprKind::Case(case) => {
            if let Some(operand) = &case.operand {
                collect_expr_relations(operand, out);
            }
            for branch in &case.whens {
                collect_expr_relations(&branch.condition, out);
                collect_expr_relations(&branch.result, out);
            }
            if let Some(else_result) = &case.else_result {
                collect_expr_relations(else_result, out);
            }
        }
        _ => {}
    }
}

/// Collects the table privileges one statement needs.
fn collect_statement_privileges(
    statement: &Statement,
    out: &mut Vec<(ObjectName, CatalogPrivilege)>,
) {
    match statement {
        Statement::Select(select) => {
            collect_select_privileges(select, out);
            if let Some(with) = &select.with {
                for cte in &with.ctes {
                    if is_data_modifying_statement(&cte.query) {
                        collect_statement_privileges(&cte.query, out);
                    }
                }
            }
        }
        Statement::Insert(insert) => {
            out.push((insert.table.clone(), CatalogPrivilege::Insert));
            collect_with_privileges(&insert.with, out);
            if let InsertSource::Select(select) = &insert.source {
                collect_select_privileges(select, out);
            }
            if let Some(conflict) = &insert.on_conflict {
                if let Some(expr) = &conflict.target_where {
                    collect_expr_privileges(expr, out);
                }
                if let rusty_sql::ast::ConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                } = &conflict.action
                {
                    for assignment in assignments {
                        collect_expr_privileges(&assignment.value, out);
                    }
                    if let Some(expr) = where_clause {
                        collect_expr_privileges(expr, out);
                    }
                }
            }
            collect_returning_privileges(&insert.returning, out);
        }
        Statement::Update(update) => {
            out.push((update.table.clone(), CatalogPrivilege::Update));
            if update.selection.is_some()
                || !update.from.is_empty()
                || !update.returning.is_empty()
            {
                out.push((update.table.clone(), CatalogPrivilege::Select));
            }
            collect_with_privileges(&update.with, out);
            collect_from_privileges(&update.from, out);
            for assignment in &update.assignments {
                collect_expr_privileges(&assignment.value, out);
                for subscript in &assignment.subscripts {
                    if let Some(expr) = &subscript.lower {
                        collect_expr_privileges(expr, out);
                    }
                    if let Some(expr) = &subscript.upper {
                        collect_expr_privileges(expr, out);
                    }
                }
            }
            if let Some(expr) = &update.selection {
                collect_expr_privileges(expr, out);
            }
            collect_returning_privileges(&update.returning, out);
        }
        Statement::Delete(delete) => {
            out.push((delete.table.clone(), CatalogPrivilege::Delete));
            if !delete.returning.is_empty() {
                out.push((delete.table.clone(), CatalogPrivilege::Select));
            }
            collect_with_privileges(&delete.with, out);
            collect_from_privileges(&delete.using, out);
            if let Some(expr) = &delete.selection {
                collect_expr_privileges(expr, out);
            }
            collect_returning_privileges(&delete.returning, out);
        }
        Statement::Truncate(truncate) => {
            for table in &truncate.tables {
                out.push((table.clone(), CatalogPrivilege::Truncate));
            }
        }
        Statement::Copy(copy) => {
            match copy.direction {
                rusty_sql::ast::CopyDirection::From => {
                    if let Some(table) = &copy.table {
                        out.push((table.clone(), CatalogPrivilege::Insert));
                    }
                }
                rusty_sql::ast::CopyDirection::To => {
                    if let Some(table) = &copy.table {
                        out.push((table.clone(), CatalogPrivilege::Select));
                    }
                    if let Some(query) = &copy.query {
                        collect_select_privileges(query, out);
                    }
                }
            }
            if let Some(statement) = &copy.statement {
                collect_statement_privileges(statement, out);
            }
            if let Some(expr) = &copy.where_clause {
                collect_expr_privileges(expr, out);
            }
        }
        Statement::Explain(explain) => {
            collect_statement_privileges(&explain.statement, out);
        }
        _ => {}
    }
}

fn collect_select_privileges(
    select: &SelectStmt,
    out: &mut Vec<(ObjectName, CatalogPrivilege)>,
) {
    let mut names = Vec::new();
    collect_select_relations(select, &mut names);
    for name in names {
        out.push((name, CatalogPrivilege::Select));
    }
}

fn collect_with_privileges(
    with: &Option<rusty_sql::ast::WithClause>,
    out: &mut Vec<(ObjectName, CatalogPrivilege)>,
) {
    if let Some(with) = with {
        for cte in &with.ctes {
            collect_statement_privileges(&cte.query, out);
        }
    }
}

fn collect_from_privileges(
    items: &[FromItem],
    out: &mut Vec<(ObjectName, CatalogPrivilege)>,
) {
    let mut names = Vec::new();
    collect_from_items(items, &mut names);
    for name in names {
        out.push((name, CatalogPrivilege::Select));
    }
}

fn collect_expr_privileges(
    expr: &Expr,
    out: &mut Vec<(ObjectName, CatalogPrivilege)>,
) {
    let mut names = Vec::new();
    collect_expr_relations(expr, &mut names);
    for name in names {
        out.push((name, CatalogPrivilege::Select));
    }
}

fn collect_returning_privileges(
    returning: &[rusty_sql::ast::SelectItem],
    out: &mut Vec<(ObjectName, CatalogPrivilege)>,
) {
    for item in returning {
        if let rusty_sql::ast::SelectItemKind::Expr(expr) = &item.kind {
            collect_expr_privileges(expr, out);
        }
    }
}

fn undefined_relation(name: &str) -> DbError {
    DbError::new("42P01", format!("relation \"{name}\" does not exist"))
}

/// All privileges `ALL PRIVILEGES` (or an empty list) expands to.
fn all_catalog_privileges(is_sequence: bool) -> CatalogPrivileges {
    let privileges: &[CatalogPrivilege] = if is_sequence {
        &[
            CatalogPrivilege::Select,
            CatalogPrivilege::Update,
            CatalogPrivilege::Usage,
        ]
    } else {
        &[
            CatalogPrivilege::Select,
            CatalogPrivilege::Insert,
            CatalogPrivilege::Update,
            CatalogPrivilege::Delete,
            CatalogPrivilege::Truncate,
            CatalogPrivilege::References,
            CatalogPrivilege::Trigger,
            CatalogPrivilege::Maintain,
        ]
    };
    let mut result = CatalogPrivileges::NONE;
    for privilege in privileges {
        result.insert(*privilege);
    }
    result
}

/// Maps one parsed privilege name to its catalog privilege set.
fn catalog_privileges(name: &str, is_sequence: bool) -> Result<CatalogPrivileges, DbError> {
    let single = |privilege: CatalogPrivilege| {
        Ok(CatalogPrivileges::from_bits(privilege.bit()))
    };
    match name {
        "ALL" => Ok(all_catalog_privileges(is_sequence)),
        "SELECT" => single(CatalogPrivilege::Select),
        "INSERT" => single(CatalogPrivilege::Insert),
        "UPDATE" => single(CatalogPrivilege::Update),
        "DELETE" => single(CatalogPrivilege::Delete),
        "TRUNCATE" if !is_sequence => single(CatalogPrivilege::Truncate),
        "REFERENCES" if !is_sequence => single(CatalogPrivilege::References),
        "TRIGGER" if !is_sequence => single(CatalogPrivilege::Trigger),
        "MAINTAIN" if !is_sequence => single(CatalogPrivilege::Maintain),
        "USAGE" if is_sequence => single(CatalogPrivilege::Usage),
        "EXECUTE" | "CREATE" | "CONNECT" | "TEMP" | "TEMPORARY" => Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid privilege type {name} for relation"),
        )),
        _ => Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("invalid privilege type {name}"),
        )),
    }
}

fn acl_datum(acl: &Acl) -> Datum {
    if acl.is_empty() {
        Datum::Null
    } else {
        Datum::Text(acl.to_text())
    }
}

fn unique_violation(index: &str) -> DbError {
    DbError::new(
        "23505",
        format!("duplicate key value violates unique constraint \"{index}\""),
    )
}

fn constraint_exists(name: &str, relation: &str) -> DbError {
    DbError::new(
        "42710",
        format!("constraint \"{name}\" for relation \"{relation}\" already exists"),
    )
}

fn constraint_missing(name: &str, relation: &str) -> DbError {
    DbError::new(
        "42704",
        format!("constraint \"{name}\" of relation \"{relation}\" does not exist"),
    )
}

fn check_constraint_violated_existing(relation: &str, name: &str) -> DbError {
    DbError::new(
        "23514",
        format!("check constraint \"{name}\" of relation \"{relation}\" is violated by some row"),
    )
}

/// Evaluates a `CHECK` expression against one row.
///
/// Returns `Ok(true)` when the row satisfies the constraint. A `NULL` result
/// satisfies `CHECK`, matching PostgreSQL's three-valued logic.
fn evaluate_check_expression(
    expression: &str,
    columns: &[String],
    values: &[Datum],
    constraint_name: &str,
) -> Result<bool, DbError> {
    let value = eval_row_expr(expression, columns, values)?;
    match value {
        Datum::Null | Datum::Bool(true) => Ok(true),
        Datum::Bool(false) => Ok(false),
        other => Err(DbError::new(
            "42804",
            format!(
                "argument of CHECK constraint \"{constraint_name}\" is of type {}, not boolean",
                other.type_name()
            ),
        )),
    }
}

/// Encodes index key values as a self-describing byte string for the B-tree.
fn encode_index_key(key: &[Datum]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in key {
        match value {
            Datum::Null => {
                put_u32(&mut bytes, 0);
                put_u32(&mut bytes, 0);
            }
            other => {
                let text = other.to_string();
                put_u32(&mut bytes, other.type_oid());
                put_u32(&mut bytes, text.len() as u32);
                bytes.extend_from_slice(text.as_bytes());
            }
        }
    }
    bytes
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
                TableStorage::Heap(Box::new(open_heap_storage(data_dir, oid, &path)?))
            }
            AccessMethod::Columnar => {
                // Columnar storage has no WAL support; recovery is heap-only.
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

const INFO_SCHEMA_TABLES_OID: Oid = Oid::new(13_300);
const INFO_SCHEMA_COLUMNS_OID: Oid = Oid::new(13_301);
const INFO_SCHEMA_VIEWS_OID: Oid = Oid::new(13_302);
const INFO_SCHEMA_SCHEMATA_OID: Oid = Oid::new(13_303);

/// Returns `true` when `oid` is a virtual information_schema relation handled
/// by the server rather than heap storage.
pub(crate) fn is_information_schema_relation(oid: Oid) -> bool {
    matches!(
        oid.value(),
        13_300 | 13_301 | 13_302 | 13_303
    )
}

/// Returns `true` when `oid` is a virtual relation generated by the server
/// rather than backed by heap storage.
fn is_virtual_relation(oid: Oid) -> bool {
    is_information_schema_relation(oid) || crate::system_views::is_virtual_view(oid)
}

/// Adds minimal information_schema relations so they can be planned and
/// queried. Their rows are generated from catalog state at scan time.
fn add_information_schema_relations(catalog: &mut Catalog) -> Result<(), DbError> {
    let namespace = rusty_catalog::INFORMATION_SCHEMA_NAMESPACE;
    let owner = BOOTSTRAP_SUPERUSER;
    let defs: &[(Oid, &str, &[(&str, u32)])] = &[
        (
            INFO_SCHEMA_TABLES_OID,
            "tables",
            &[
                ("table_catalog", oid::OID_TEXT),
                ("table_schema", oid::OID_TEXT),
                ("table_name", oid::OID_TEXT),
                ("table_type", oid::OID_TEXT),
            ],
        ),
        (
            INFO_SCHEMA_COLUMNS_OID,
            "columns",
            &[
                ("table_catalog", oid::OID_TEXT),
                ("table_schema", oid::OID_TEXT),
                ("table_name", oid::OID_TEXT),
                ("column_name", oid::OID_TEXT),
                ("ordinal_position", oid::OID_INT4),
                ("column_default", oid::OID_TEXT),
                ("is_nullable", oid::OID_TEXT),
                ("data_type", oid::OID_TEXT),
            ],
        ),
        (
            INFO_SCHEMA_VIEWS_OID,
            "views",
            &[
                ("table_catalog", oid::OID_TEXT),
                ("table_schema", oid::OID_TEXT),
                ("table_name", oid::OID_TEXT),
                ("view_definition", oid::OID_TEXT),
            ],
        ),
        (
            INFO_SCHEMA_SCHEMATA_OID,
            "schemata",
            &[
                ("catalog_name", oid::OID_TEXT),
                ("schema_name", oid::OID_TEXT),
                ("schema_owner", oid::OID_TEXT),
                ("default_character_set_catalog", oid::OID_TEXT),
                ("default_character_set_schema", oid::OID_TEXT),
                ("default_character_set_name", oid::OID_TEXT),
                ("sql_path", oid::OID_TEXT),
            ],
        ),
    ];

    for (rel_oid, name, columns) in defs {
        if catalog.relation_by_oid(*rel_oid).is_ok() {
            continue;
        }
        let mut relation = Relation::new(*rel_oid, *name, namespace, RelKind::Table, owner)
            .map_err(catalog_error)?;
        for (index, (col_name, type_oid)) in columns.iter().enumerate() {
            let attr = Attribute::new(*col_name, Oid::new(*type_oid), (index + 1) as i16)
                .map_err(catalog_error)?;
            relation.columns.push(attr);
        }
        catalog.add_relation(relation).map_err(catalog_error)?;
    }
    Ok(())
}

/// Adds the columns `psql` reads that the stored system relation definitions
/// do not carry yet. The values are supplied by the scan adapter.
fn add_system_aliases(catalog: &mut Catalog) -> Result<(), DbError> {
    let aliases = [
        (PG_ATTRIBUTE_RELATION, "atthasdef", oid::OID_BOOL),
        (PG_DATABASE_RELATION, "datcollate", oid::OID_TEXT),
        (PG_DATABASE_RELATION, "datctype", oid::OID_TEXT),
        (PG_DATABASE_RELATION, "datconnlimit", oid::OID_INT4),
        (PG_AUTHID_RELATION, "rolvaliduntil", oid::OID_TIMESTAMPTZ),
        (PG_TYPE_RELATION, "typtype", oid::OID_TEXT),
        (PG_TYPE_RELATION, "typowner", oid::OID_OID),
        (PG_TYPE_RELATION, "typbasetype", oid::OID_OID),
        (PG_TYPE_RELATION, "typnotnull", oid::OID_BOOL),
        (PG_TYPE_RELATION, "typdefault", oid::OID_TEXT),
        (PG_TYPE_RELATION, "typrelid", oid::OID_OID),
        (PG_PROC_RELATION, "prolang", oid::OID_OID),
        (PG_PROC_RELATION, "proargnames", oid::OID_TEXT),
        (PG_PROC_RELATION, "proargmodes", oid::OID_TEXT),
    ];
    for (relation_oid, name, type_oid) in aliases {
        let relation = match catalog.relation_by_oid(relation_oid) {
            Ok(relation) => relation,
            Err(_) => continue,
        };
        if relation.attribute(name).is_ok() {
            continue;
        }
        let attnum = relation
            .columns
            .iter()
            .map(|attribute| attribute.attnum)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        catalog
            .add_attribute(
                relation_oid,
                Attribute::new(name, Oid::new(type_oid), attnum).map_err(catalog_error)?,
            )
            .map_err(catalog_error)?;
    }
    Ok(())
}

/// Copies the catalog's databases, roles, relations and indexes into the
/// statistics directory so the `pg_stat_*` relations can render names.
fn register_catalog(stats: &StatsHandle, catalog: &Catalog) {
    for database in catalog.databases() {
        stats.register_database(database.oid.value(), &database.name);
    }
    for role in catalog.roles() {
        stats.register_role(role.oid.value(), &role.name);
    }
    for relation in catalog.relations() {
        let schema = catalog
            .namespace_by_oid(relation.namespace)
            .map_or("pg_catalog", |namespace| namespace.name.as_str());
        stats.register_relation(
            relation.oid.value(),
            &relation.name,
            schema,
            false,
            relation.is_system(),
            None,
        );
    }
    for index in catalog.indexes() {
        let schema = catalog
            .namespace_by_oid(index.namespace)
            .map_or("pg_catalog", |namespace| namespace.name.as_str());
        stats.register_relation(
            index.oid.value(),
            &index.name,
            schema,
            true,
            true,
            Some(index.relation.value()),
        );
    }
}

/// Returns the value of a compatibility column that has no stored data.
fn alias_value(name: &str) -> Datum {
    match name {
        "atthasdef" => Datum::Bool(false),
        "datcollate" | "datctype" => Datum::Text("C".to_owned()),
        "datconnlimit" => Datum::Int4(-1),
        "typtype" => Datum::Text("b".to_owned()),
        "typowner" => Datum::Oid(BOOTSTRAP_SUPERUSER.value()),
        "typbasetype" | "typrelid" | "prolang" => Datum::Oid(0),
        "typnotnull" => Datum::Bool(false),
        _ => Datum::Null,
    }
}

/// Projects a stored row onto the visible schema, filling missing columns
/// from defaults and compatibility values.
fn project_row(
    row: Vec<Datum>,
    schema: &[PlanColumn],
    mapping: &[Option<usize>],
    defaults: &[Option<Datum>],
) -> Vec<Datum> {
    schema
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let stored = mapping
                .get(index)
                .copied()
                .flatten()
                .and_then(|position| row.get(position).cloned());
            match stored {
                Some(value) if is_alias_column(&column.name) && value.is_null() => {
                    alias_value(&column.name)
                }
                Some(value) => value,
                None => {
                    if let Some(default) = defaults.get(index).and_then(Clone::clone) {
                        default
                    } else if is_alias_column(&column.name) {
                        alias_value(&column.name)
                    } else {
                        Datum::Null
                    }
                }
            }
        })
        .collect()
}

/// Maps each visible column to its position in the stored tuple.
///
/// Stored rows are kept in visible-attribute order. Missing trailing values
/// (for example after `ADD COLUMN` without a storage rewrite) are filled from
/// defaults during projection.
fn column_mapping(catalog: &Catalog, relation_oid: Oid) -> Result<Vec<Option<usize>>, DbError> {
    let relation = catalog
        .relation_by_oid(relation_oid)
        .map_err(catalog_error)?;
    Ok((0..relation.visible_attributes().count())
        .map(Some)
        .collect())
}

fn is_alias_column(name: &str) -> bool {
    matches!(
        name,
        "atthasdef"
            | "datcollate"
            | "datctype"
            | "datconnlimit"
            | "rolvaliduntil"
            | "typtype"
            | "typowner"
            | "typbasetype"
            | "typnotnull"
            | "typdefault"
            | "typrelid"
            | "prolang"
            | "proargnames"
            | "proargmodes"
    )
}

/// Applies engine-persisted DDL metadata to a freshly loaded catalog image.
/// Copies the user-visible type metadata needed by the planner into a
/// catalog: composite type attributes and the declared type of each column
/// whose execution type differs from what the user wrote.
fn apply_type_metadata_to_catalog(catalog: &mut Catalog, ddl: &DdlState) {
    for meta in ddl.types.values() {
        if meta.kind == UserTypeKind::Composite {
            catalog.set_composite_fields(
                Oid::new(meta.oid),
                meta.attributes
                    .iter()
                    .map(|attribute| {
                        (attribute.name.clone(), Oid::new(attribute.type_oid))
                    })
                    .collect(),
            );
        }
    }
    for (&(relation, attnum), &type_oid) in &ddl.declared_types {
        catalog.set_declared_type(Oid::new(relation), attnum, Oid::new(type_oid));
    }
}

fn apply_ddl_metadata_to_catalog(catalog: &mut Catalog, ddl: &DdlState) -> Result<(), DbError> {
    for namespace in ddl.namespaces.values() {
        let entry = Namespace::new(
            Oid::new(namespace.oid),
            &namespace.name,
            Oid::new(namespace.owner),
        )
        .map_err(catalog_error)?;
        catalog.replace_namespace(entry).map_err(catalog_error)?;
    }
    for meta in ddl.types.values() {
        let category = TypeCategory::from_code(meta.category).unwrap_or(TypeCategory::User);
        let mut entry = TypeEntry::new(
            Oid::new(meta.oid),
            &meta.name,
            Oid::new(meta.namespace),
            meta.typlen,
            meta.typbyval,
            category,
        )
        .map_err(catalog_error)?
        .with_array(Oid::new(meta.array_oid));
        entry.element_oid = Oid::new(meta.element_oid);
        catalog.replace_type(entry).map_err(catalog_error)?;
    }
    for meta in ddl.functions.values() {
        catalog
            .replace_function(meta.entry.clone())
            .map_err(catalog_error)?;
    }
    for meta in ddl.databases.values() {
        let mut entry = DatabaseEntry::new(Oid::new(meta.oid), &meta.name, Oid::new(meta.owner))
            .map_err(catalog_error)?;
        entry.encoding = meta.encoding;
        entry.allow_connections = meta.allow_connections;
        entry.is_template = meta.is_template;
        catalog.replace_database(entry).map_err(catalog_error)?;
    }
    for meta in ddl.roles.values() {
        catalog
            .replace_role(meta.entry.clone())
            .map_err(catalog_error)?;
    }
    for membership in ddl.auth_members.values() {
        if catalog.auth_member(membership.role, membership.member).is_none() {
            catalog
                .add_auth_member(*membership)
                .map_err(catalog_error)?;
        }
    }
    for (oid, statistics) in &ddl.relation_statistics {
        catalog.set_relation_statistics(Oid::new(*oid), statistics.clone());
    }
    apply_rel_acls_to_catalog(catalog, ddl);
    Ok(())
}

/// Applies persisted relation and column ACLs to catalog entries that
/// already exist; callers re-run this after stored relations are merged.
fn apply_rel_acls_to_catalog(catalog: &mut Catalog, ddl: &DdlState) {
    for (oid, text) in &ddl.acls {
        let Ok(mut relation) = catalog.relation_by_oid(Oid::new(*oid)).map(Clone::clone) else {
            continue;
        };
        if let Ok(acl) = Acl::parse(text) {
            relation.acl = acl;
            let _ = catalog.replace_relation(relation);
        }
    }
    for ((oid, attnum), text) in &ddl.column_acls {
        let Ok(mut relation) = catalog.relation_by_oid(Oid::new(*oid)).map(Clone::clone) else {
            continue;
        };
        if let Ok(acl) = Acl::parse(text) {
            for attribute in &mut relation.columns {
                if attribute.attnum == *attnum {
                    attribute.acl = acl.clone();
                }
            }
            let _ = catalog.replace_relation(relation);
        }
    }
}

/// Merges relation metadata read from `relations.catalog` into an existing
/// catalog entry, preserving attributes, defaults, inheritance and partition
/// information.
fn merge_stored_relation(catalog: &mut Catalog, stored: &Relation) -> Result<(), DbError> {
    let Ok(existing) = catalog.relation_by_oid(stored.oid) else {
        return Ok(());
    };
    let mut merged = existing.clone();
    for attribute in &stored.columns {
        if let Some(target) = merged
            .columns
            .iter_mut()
            .find(|candidate| candidate.attnum == attribute.attnum)
        {
            if target.default_expr.is_none() {
                target.default_expr = attribute.default_expr.clone();
            }
            if attribute.dropped {
                target.dropped = true;
            }
        } else {
            merged.columns.push(attribute.clone());
        }
    }
    if merged.parents.is_empty() {
        merged.parents = stored.parents.clone();
    }
    if merged.partition_bound.is_none() {
        merged.partition_bound = stored.partition_bound.clone();
    }
    if merged.partition_key.is_none() {
        merged.partition_key = stored.partition_key.clone();
    }
    merged.options = stored.options.clone();
    merged.relkind = stored.relkind;
    merged.name = stored.name.clone();
    merged.namespace = stored.namespace;
    merged.owner = stored.owner;
    merged.row_security = stored.row_security;
    merged.force_row_security = stored.force_row_security;
    merged.relpages = stored.relpages;
    merged.reltuples = stored.reltuples;
    catalog.replace_relation(merged).map_err(catalog_error)?;
    Ok(())
}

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

fn read_relations_file(path: &Path) -> Result<(Vec<Relation>, Vec<IndexEntry>), DbError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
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
    if version == 0 || version > RELATIONS_VERSION {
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
    let mut indexes: Vec<IndexEntry> = Vec::new();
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
                if version >= 3 {
                    relation.row_security = reader.u8()? != 0;
                    relation.force_row_security = reader.u8()? != 0;
                }
                if version >= 4 {
                    relation.relpages = i32::from_ne_bytes(reader.u32()?.to_ne_bytes());
                    relation.reltuples = f32::from_bits(reader.u32()?);
                }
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
            b'I' => {
                let oid = Oid::new(reader.u32()?);
                let namespace = Oid::new(reader.u32()?);
                let relation = Oid::new(reader.u32()?);
                let access_method = Oid::new(reader.u32()?);
                let unique = reader.u8()? != 0;
                let primary = reader.u8()? != 0;
                let column_count = reader.u32()?;
                let mut columns = Vec::with_capacity(column_count as usize);
                for _ in 0..column_count {
                    columns.push(reader.i16()?);
                }
                let expression_count = reader.u32()?;
                let mut expressions = Vec::with_capacity(expression_count as usize);
                for _ in 0..expression_count {
                    expressions.push(reader.string()?);
                }
                let predicate = if reader.u8()? != 0 {
                    Some(reader.string()?)
                } else {
                    None
                };
                let name = reader.string()?;
                let mut entry = IndexEntry::new(oid, &name, namespace, relation, access_method)
                    .map_err(catalog_error)?
                    .with_unique(unique)
                    .with_primary(primary)
                    .with_columns(columns);
                for expression in expressions {
                    entry = entry.with_expression(expression);
                }
                if let Some(predicate) = predicate {
                    entry = entry.with_predicate(predicate);
                }
                indexes.push(entry);
            }
            b'P' => {
                let oid = reader.u32()?;
                let relation = relations
                    .get_mut(&oid)
                    .ok_or_else(|| corrupt_relations(path, "inheritance precedes its relation"))?;
                let parent_count = reader.u32()?;
                let mut parents = Vec::with_capacity(parent_count as usize);
                for _ in 0..parent_count {
                    parents.push(Oid::new(reader.u32()?));
                }
                relation.parents = parents;
                let strategy = reader.u8()?;
                relation.partition_key = if strategy == u8::MAX {
                    None
                } else {
                    let count = reader.u32()?;
                    let mut columns = Vec::with_capacity(count as usize);
                    for _ in 0..count {
                        let attnum = reader.i16()?;
                        let expression = if reader.u8()? != 0 {
                            Some(reader.string()?)
                        } else {
                            None
                        };
                        columns.push(rusty_catalog::PartitionKeyColumn { attnum, expression });
                    }
                    let strategy = match strategy {
                        0 => rusty_catalog::PartitionStrategy::Range,
                        1 => rusty_catalog::PartitionStrategy::List,
                        2 => rusty_catalog::PartitionStrategy::Hash,
                        other => {
                            return Err(corrupt_relations(
                                path,
                                &format!("unknown partition strategy {other}"),
                            ));
                        }
                    };
                    Some(rusty_catalog::PartitionKey::new(strategy, columns))
                };
                relation.partition_bound = decode_partition_bound(&mut reader)?;
            }
            other => {
                return Err(corrupt_relations(
                    path,
                    &format!("unknown record tag {other}"),
                ));
            }
        }
    }
    Ok((relations.into_values().collect(), indexes))
}

/// Returns the next attribute number to assign to a new column. Attribute
/// numbers are never reused, so dropped columns keep theirs.
fn next_attnum(attributes: &[Attribute]) -> i16 {
    attributes
        .iter()
        .map(|attribute| attribute.attnum)
        .max()
        .unwrap_or(0)
        + 1
}

/// Converts a parsed `PARTITION BY` clause into a catalog partition key.
///
/// Only column references are supported as key columns; expressions over
/// columns are rejected. `LIST` partitioning takes exactly one key column,
/// matching PostgreSQL.
fn parse_partition_key(
    partition_by: &rusty_sql::ast::PartitionBy,
    attributes: &[Attribute],
) -> Result<rusty_catalog::PartitionKey, DbError> {
    use rusty_catalog::{PartitionKey, PartitionKeyColumn, PartitionStrategy};
    use rusty_sql::ast::PartitionStrategy as SqlStrategy;

    let strategy = match partition_by.strategy {
        SqlStrategy::Range => PartitionStrategy::Range,
        SqlStrategy::List => PartitionStrategy::List,
        SqlStrategy::Hash => PartitionStrategy::Hash,
    };
    if partition_by.columns.is_empty() {
        return Err(DbError::new(
            "42P17",
            "partition key must have at least one column",
        ));
    }
    if strategy == PartitionStrategy::List && partition_by.columns.len() > 1 {
        return Err(DbError::new(
            "42P17",
            "cannot use \"list\" partition strategy with more than one column",
        ));
    }
    let mut columns = Vec::with_capacity(partition_by.columns.len());
    for expression in &partition_by.columns {
        let column = match &expression.kind {
            ExprKind::ColumnRef(column) if column.parts.len() == 1 => &column.parts[0],
            _ => {
                return Err(DbError::feature_not_supported(
                    "expressions in partition keys",
                ));
            }
        };
        let attribute = attributes
            .iter()
            .find(|attribute| !attribute.dropped && attribute.name == column.value)
            .ok_or_else(|| {
                DbError::new(
                    sqlstate::UNDEFINED_COLUMN,
                    format!("column \"{}\" named in key does not exist", column.value),
                )
            })?;
        columns.push(PartitionKeyColumn::column(attribute.attnum));
    }
    Ok(PartitionKey::new(strategy, columns))
}

/// Converts one SQL bound expression into a catalog bound value.
fn partition_bound_value(
    expression: &rusty_sql::ast::Expr,
) -> Result<rusty_catalog::PartitionBoundValue, DbError> {
    use rusty_catalog::PartitionBoundValue;
    use rusty_sql::ast::{Literal, UnaryOp};
    match &expression.kind {
        ExprKind::Literal(Literal::String(text)) | ExprKind::Literal(Literal::Number(text)) => {
            Ok(PartitionBoundValue::Value(text.clone()))
        }
        ExprKind::Literal(Literal::Boolean(value)) => {
            Ok(PartitionBoundValue::Value(value.to_string()))
        }
        ExprKind::Literal(Literal::Null) => Ok(PartitionBoundValue::Null),
        ExprKind::ColumnRef(column) if column.parts.len() == 1 => {
            let word = column.parts[0].value.to_ascii_lowercase();
            match word.as_str() {
                "minvalue" => Ok(PartitionBoundValue::MinValue),
                "maxvalue" => Ok(PartitionBoundValue::MaxValue),
                "null" => Ok(PartitionBoundValue::Null),
                other => Err(DbError::new(
                    "42601",
                    format!("unexpected partition bound value \"{other}\""),
                )),
            }
        }
        ExprKind::Unary {
            op: UnaryOp::Minus,
            expr,
        } => match &expr.kind {
            ExprKind::Literal(Literal::Number(text)) => {
                Ok(PartitionBoundValue::Value(format!("-{text}")))
            }
            _ => Err(DbError::feature_not_supported(
                "computed partition bound values",
            )),
        },
        ExprKind::Unary {
            op: UnaryOp::Plus,
            expr,
        } => partition_bound_value(expr),
        _ => Err(DbError::feature_not_supported(
            "computed partition bound values",
        )),
    }
}

fn partition_bound_text(value: &rusty_catalog::PartitionBoundValue) -> String {
    value.render_display()
}

/// Compares two bound values for range partitioning.
fn compare_bound_values(
    left: &rusty_catalog::PartitionBoundValue,
    right: &rusty_catalog::PartitionBoundValue,
) -> std::cmp::Ordering {
    use rusty_catalog::PartitionBoundValue;
    use std::cmp::Ordering;
    match (left, right) {
        (PartitionBoundValue::MinValue, PartitionBoundValue::MinValue)
        | (PartitionBoundValue::MaxValue, PartitionBoundValue::MaxValue) => Ordering::Equal,
        (PartitionBoundValue::MinValue, _) | (_, PartitionBoundValue::MaxValue) => Ordering::Less,
        (PartitionBoundValue::MaxValue, _) | (_, PartitionBoundValue::MinValue) => {
            Ordering::Greater
        }
        (PartitionBoundValue::Null, PartitionBoundValue::Null) => Ordering::Equal,
        (PartitionBoundValue::Null, _) => Ordering::Greater,
        (_, PartitionBoundValue::Null) => Ordering::Less,
        (PartitionBoundValue::Value(a), PartitionBoundValue::Value(b)) => {
            match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
                (Ok(x), Ok(y)) => x.partial_cmp(&y).unwrap_or_else(|| a.cmp(b)),
                _ => a.cmp(b),
            }
        }
    }
}

fn compare_bound_rows(
    left: &[rusty_catalog::PartitionBoundValue],
    right: &[rusty_catalog::PartitionBoundValue],
) -> std::cmp::Ordering {
    for (a, b) in left.iter().zip(right.iter()) {
        let ordering = compare_bound_values(a, b);
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// Converts a parsed partition bound into a catalog bound, checking the
/// shape against the parent's partition key.
fn parse_partition_bound(
    bound: &rusty_sql::ast::PartitionBound,
    key: &rusty_catalog::PartitionKey,
    _attributes: &[Attribute],
) -> Result<rusty_catalog::PartitionBound, DbError> {
    use rusty_catalog::{PartitionBound as Out, PartitionStrategy};
    use rusty_sql::ast::PartitionBound as In;

    let key_count = key.columns.len();
    match bound {
        In::In(values) => {
            if key.strategy != PartitionStrategy::List {
                return Err(DbError::new(
                    "42P17",
                    "cannot use \"FOR VALUES IN\" with non-list partitioning",
                ));
            }
            if key_count != 1 {
                return Err(DbError::new(
                    "42P17",
                    "cannot use \"list\" partition strategy with more than one column",
                ));
            }
            let mut rows = Vec::with_capacity(values.len());
            for value in values {
                rows.push(vec![partition_bound_value(value)?]);
            }
            Ok(Out::List { values: rows })
        }
        In::FromTo { from, to } => {
            if key.strategy != PartitionStrategy::Range {
                return Err(DbError::new(
                    "42P17",
                    "cannot use \"FOR VALUES FROM\" with non-range partitioning",
                ));
            }
            if from.len() != key_count || to.len() != key_count {
                return Err(DbError::new(
                    "42P17",
                    "FROM must specify exactly one value per partitioning column",
                ));
            }
            let from: Vec<_> = from
                .iter()
                .map(partition_bound_value)
                .collect::<Result<_, _>>()?;
            let to: Vec<_> = to
                .iter()
                .map(partition_bound_value)
                .collect::<Result<_, _>>()?;
            if compare_bound_rows(&from, &to) != std::cmp::Ordering::Less {
                let describe = |values: &[rusty_catalog::PartitionBoundValue]| {
                    values
                        .iter()
                        .map(partition_bound_text)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(DbError::new(
                    "42P17",
                    format!("empty range bound specified for partition"),
                )
                .with_detail(format!(
                    "Specified lower bound ({}) is greater than or equal to upper bound ({}).",
                    describe(&from),
                    describe(&to)
                )));
            }
            Ok(Out::Range { from, to })
        }
        In::With { modulus, remainder } => {
            if key.strategy != PartitionStrategy::Hash {
                return Err(DbError::new(
                    "42P17",
                    "cannot use \"FOR VALUES WITH\" with non-hash partitioning",
                ));
            }
            if key_count != 1 {
                return Err(DbError::new(
                    "42P17",
                    "cannot use \"hash\" partition strategy with more than one column",
                ));
            }
            let parse_u32 =
                |expression: &rusty_sql::ast::Expr, what: &str| -> Result<u32, DbError> {
                    match partition_bound_value(expression)? {
                        rusty_catalog::PartitionBoundValue::Value(text) => text
                            .parse::<u32>()
                            .map_err(|_| {
                                DbError::new(
                                    "22P02",
                                    format!("invalid input syntax for type integer: \"{text}\""),
                                )
                            })
                            .and_then(|value| {
                                if value == 0 && what == "modulus" {
                                    Err(DbError::new(
                                        "42P16",
                                        "modulus for hash partition must be at least 2",
                                    ))
                                } else {
                                    Ok(value)
                                }
                            }),
                        _ => Err(DbError::new(
                            "42601",
                            format!("expected an integer for {what}"),
                        )),
                    }
                };
            let modulus = parse_u32(modulus, "modulus")?;
            let remainder = parse_u32(remainder, "remainder")?;
            if modulus < 2 {
                return Err(DbError::new(
                    "42P16",
                    "modulus for hash partition must be at least 2",
                ));
            }
            if remainder >= modulus {
                return Err(DbError::new(
                    "42P16",
                    "remainder for hash partition must be less than modulus",
                ));
            }
            Ok(Out::Hash { modulus, remainder })
        }
        In::Default => Ok(Out::Default),
    }
}

impl EngineInner {
    /// Rejects a new partition whose bound overlaps a sibling's bound or an
    /// existing default partition.
    fn check_partition_overlap(
        &self,
        parent: Oid,
        _oid: Oid,
        name: &str,
        bound: Option<&rusty_catalog::PartitionBound>,
    ) -> Result<(), DbError> {
        use rusty_catalog::PartitionBound;
        let Some(bound) = bound else {
            return Ok(());
        };
        for other in self.catalog.partitions(parent) {
            if other.oid.value() == _oid.value() {
                continue;
            }
            let Some(existing) = other.partition_bound.as_ref() else {
                continue;
            };
            let overlaps = match (bound, existing) {
                (PartitionBound::Default, PartitionBound::Default) => {
                    return Err(DbError::new(
                        "42P17",
                        format!(
                            "partition \"{name}\" conflicts with existing default partition \"{}\"",
                            other.name
                        ),
                    ));
                }
                (
                    PartitionBound::Range { from, to },
                    PartitionBound::Range {
                        from: other_from,
                        to: other_to,
                    },
                ) => {
                    compare_bound_rows(from, other_to) == std::cmp::Ordering::Less
                        && compare_bound_rows(other_from, to) == std::cmp::Ordering::Less
                }
                (PartitionBound::List { values }, PartitionBound::List { values: other }) => {
                    values.iter().any(|row| other.contains(row))
                }
                (
                    PartitionBound::Hash { modulus, remainder },
                    PartitionBound::Hash {
                        modulus: other_modulus,
                        remainder: other_remainder,
                    },
                ) => modulus == other_modulus && remainder == other_remainder,
                _ => false,
            };
            if overlaps {
                return Err(DbError::new(
                    "42P17",
                    format!(
                        "partition \"{name}\" would overlap partition \"{}\"",
                        other.name
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Evaluates a constant SQL expression to its text form for partition
/// routing.
fn constant_text(expression: &rusty_sql::ast::Expr) -> Result<String, DbError> {
    use rusty_sql::ast::{Literal, UnaryOp};
    match &expression.kind {
        ExprKind::Literal(Literal::String(text)) | ExprKind::Literal(Literal::Number(text)) => {
            Ok(text.clone())
        }
        ExprKind::Literal(Literal::Boolean(value)) => Ok(value.to_string()),
        ExprKind::Literal(Literal::Null) => Ok(String::new()),
        ExprKind::Unary {
            op: UnaryOp::Minus,
            expr,
        } => Ok(format!("-{}", constant_text(expr)?)),
        ExprKind::Unary {
            op: UnaryOp::Plus,
            expr,
        } => constant_text(expr),
        ExprKind::Cast { expr, .. } => constant_text(expr),
        _ => Err(DbError::feature_not_supported(
            "non-constant partition key expressions",
        )),
    }
}

/// Returns whether a partition bound accepts a row's key values.
fn bound_matches(
    bound: &rusty_catalog::PartitionBound,
    _key: &rusty_catalog::PartitionKey,
    key_values: &[rusty_catalog::PartitionBoundValue],
) -> bool {
    use rusty_catalog::{PartitionBound, PartitionBoundValue};
    if key_values
        .iter()
        .any(|value| matches!(value, PartitionBoundValue::Null))
    {
        return false;
    }
    match bound {
        PartitionBound::Default => false,
        PartitionBound::Range { from, to } => {
            key_values.len() == from.len()
                && key_values.len() == to.len()
                && compare_bound_rows(key_values, from) != std::cmp::Ordering::Less
                && compare_bound_rows(key_values, to) == std::cmp::Ordering::Less
        }
        PartitionBound::List { values } => values.iter().any(|row| {
            row.len() == key_values.len()
                && row
                    .iter()
                    .zip(key_values.iter())
                    .all(|(a, b)| compare_bound_values(a, b) == std::cmp::Ordering::Equal)
        }),
        PartitionBound::Hash { modulus, remainder } => {
            let mut row_hash: u64 = 0;
            for value in key_values {
                let PartitionBoundValue::Value(text) = value else {
                    continue;
                };
                let element_hash = match text.parse::<i32>() {
                    Ok(value) => hash_bytes_uint32_extended(value as u32, HASH_PARTITION_SEED),
                    Err(_) => hash_bytes_extended(text.as_bytes(), HASH_PARTITION_SEED),
                };
                row_hash = hash_combine64(row_hash, element_hash);
            }
            row_hash % u64::from(*modulus) == u64::from(*remainder)
        }
    }
}

/// The seed PostgreSQL mixes into partition-key hashes.
const HASH_PARTITION_SEED: u64 = 0x7A5B_2236_7996_DCFD;

/// PostgreSQL's `hash_combine64`.
fn hash_combine64(a: u64, b: u64) -> u64 {
    a ^ b
        .wrapping_add(0x49a0_f4dd_15e5_a8e3)
        .wrapping_add(a << 54)
        .wrapping_add(a >> 7)
}

/// PostgreSQL's `hash_bytes_uint32_extended` (the support function of
/// `hashint4` used for hash partitioning).
fn hash_bytes_uint32_extended(key: u32, seed: u64) -> u64 {
    let mut a = 0x9e37_79b9u32.wrapping_add(4).wrapping_add(3923095);
    let mut b = a;
    let mut c = a;
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    a = a.wrapping_add(key);
    final_mix(&mut a, &mut b, &mut c);
    (u64::from(b) << 32) | u64::from(c)
}

/// PostgreSQL's `hash_bytes_extended` (the support function of
/// `hashtextextended` used for hash partitioning).
fn hash_bytes_extended(bytes: &[u8], seed: u64) -> u64 {
    let len = bytes.len();
    let mut a = 0x9e37_79b9u32
        .wrapping_add(len as u32)
        .wrapping_add(3923095);
    let mut b = a;
    let mut c = a;
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    let mut chunks = bytes.chunks_exact(12);
    for chunk in &mut chunks {
        a = a.wrapping_add(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        b = b.wrapping_add(u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]));
        c = c.wrapping_add(u32::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11],
        ]));
        mix(&mut a, &mut b, &mut c);
    }
    let tail = chunks.remainder();
    let mut ta = 0u32;
    let mut tb = 0u32;
    let mut tc = 0u32;
    if !tail.is_empty() {
        ta |= u32::from(tail[0]);
    }
    if tail.len() >= 2 {
        ta |= u32::from(tail[1]) << 8;
    }
    if tail.len() >= 3 {
        ta |= u32::from(tail[2]) << 16;
    }
    if tail.len() >= 4 {
        ta |= u32::from(tail[3]) << 24;
    }
    if tail.len() >= 5 {
        tb |= u32::from(tail[4]);
    }
    if tail.len() >= 6 {
        tb |= u32::from(tail[5]) << 8;
    }
    if tail.len() >= 7 {
        tb |= u32::from(tail[6]) << 16;
    }
    if tail.len() >= 8 {
        tb |= u32::from(tail[7]) << 24;
    }
    if tail.len() >= 9 {
        tc |= u32::from(tail[8]) << 8;
    }
    if tail.len() >= 10 {
        tc |= u32::from(tail[9]) << 16;
    }
    if tail.len() >= 11 {
        tc |= u32::from(tail[10]) << 24;
    }
    a = a.wrapping_add(ta);
    b = b.wrapping_add(tb);
    c = c.wrapping_add(tc);
    final_mix(&mut a, &mut b, &mut c);
    (u64::from(b) << 32) | u64::from(c)
}

/// PostgreSQL's `final` mixing step.
fn final_mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    let (mut x, mut y, mut z) = (*a, *b, *c);
    z ^= y;
    z = z.wrapping_sub(y.rotate_left(14));
    x ^= z;
    x = x.wrapping_sub(z.rotate_left(11));
    y ^= x;
    y = y.wrapping_sub(x.rotate_left(25));
    z ^= y;
    z = z.wrapping_sub(y.rotate_left(16));
    x ^= z;
    x = x.wrapping_sub(z.rotate_left(4));
    y ^= x;
    y = y.wrapping_sub(x.rotate_left(14));
    z ^= y;
    z = z.wrapping_sub(y.rotate_left(24));
    *a = x;
    *b = y;
    *c = z;
}

/// PostgreSQL's `mix` step.
fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    let (mut x, mut y, mut z) = (*a, *b, *c);
    x = x.wrapping_sub(z);
    x ^= z.rotate_left(4);
    z = z.wrapping_add(y);
    y = y.wrapping_sub(x);
    y ^= x.rotate_left(6);
    x = x.wrapping_add(z);
    z = z.wrapping_sub(y);
    z ^= y.rotate_left(8);
    y = y.wrapping_add(x);
    x = x.wrapping_sub(z);
    x ^= z.rotate_left(16);
    z = z.wrapping_add(y);
    y = y.wrapping_sub(x);
    y ^= x.rotate_left(19);
    x = x.wrapping_add(z);
    z = z.wrapping_sub(y);
    z ^= y.rotate_left(4);
    y = y.wrapping_add(x);
    *a = x;
    *b = y;
    *c = z;
}

fn encode_partition_bound(payload: &mut Vec<u8>, bound: &rusty_catalog::PartitionBound) {
    use rusty_catalog::PartitionBound;
    match bound {
        PartitionBound::Range { from, to } => {
            payload.push(1);
            encode_bound_values(payload, from);
            encode_bound_values(payload, to);
        }
        PartitionBound::List { values } => {
            payload.push(2);
            put_u32(payload, values.len() as u32);
            for row in values {
                encode_bound_values(payload, row);
            }
        }
        PartitionBound::Hash { modulus, remainder } => {
            payload.push(3);
            put_u32(payload, *modulus);
            put_u32(payload, *remainder);
        }
        PartitionBound::Default => payload.push(4),
    }
}

fn encode_bound_values(payload: &mut Vec<u8>, values: &[rusty_catalog::PartitionBoundValue]) {
    use rusty_catalog::PartitionBoundValue;
    put_u32(payload, values.len() as u32);
    for value in values {
        match value {
            PartitionBoundValue::MinValue => payload.push(0),
            PartitionBoundValue::MaxValue => payload.push(1),
            PartitionBoundValue::Null => payload.push(2),
            PartitionBoundValue::Value(text) => {
                payload.push(3);
                put_str(payload, text);
            }
        }
    }
}

fn decode_partition_bound(
    reader: &mut RelationReader<'_>,
) -> Result<Option<rusty_catalog::PartitionBound>, DbError> {
    use rusty_catalog::PartitionBound;
    let tag = reader.u8()?;
    let bound = match tag {
        0 => return Ok(None),
        1 => PartitionBound::Range {
            from: decode_bound_values(reader)?,
            to: decode_bound_values(reader)?,
        },
        2 => {
            let count = reader.u32()?;
            let mut values = Vec::with_capacity(count as usize);
            for _ in 0..count {
                values.push(decode_bound_values(reader)?);
            }
            PartitionBound::List { values }
        }
        3 => PartitionBound::Hash {
            modulus: reader.u32()?,
            remainder: reader.u32()?,
        },
        4 => PartitionBound::Default,
        other => {
            return Err(DbError::new(
                sqlstate::INTERNAL_ERROR,
                format!("unknown partition bound tag {other}"),
            ));
        }
    };
    Ok(Some(bound))
}

fn decode_bound_values(
    reader: &mut RelationReader<'_>,
) -> Result<Vec<rusty_catalog::PartitionBoundValue>, DbError> {
    use rusty_catalog::PartitionBoundValue;
    let count = reader.u32()?;
    let mut values = Vec::with_capacity(count as usize);
    for _ in 0..count {
        values.push(match reader.u8()? {
            0 => PartitionBoundValue::MinValue,
            1 => PartitionBoundValue::MaxValue,
            2 => PartitionBoundValue::Null,
            3 => PartitionBoundValue::Value(reader.string()?),
            other => {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    format!("unknown partition bound value tag {other}"),
                ));
            }
        });
    }
    Ok(values)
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

    fn i16(&mut self) -> Result<i16, DbError> {
        Ok(i16::from_le_bytes(
            self.take(2)?.try_into().expect("two-byte slice"),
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

fn txn_error(error: rusty_txn::TxnError) -> DbError {
    error.into()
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

/// A text value at `position`, if the column holds text.
fn row_text(row: &[Datum], position: usize) -> Option<&str> {
    match row.get(position) {
        Some(Datum::Text(value)) => Some(value.as_str()),
        _ => None,
    }
}

/// An OID value at `position`.
fn row_oid(row: &[Datum], position: usize) -> Option<u32> {
    match row.get(position) {
        Some(Datum::Oid(value)) => Some(*value),
        _ => None,
    }
}

/// A boolean value at `position`.
fn row_bool(row: &[Datum], position: usize) -> Option<bool> {
    match row.get(position) {
        Some(Datum::Bool(value)) => Some(*value),
        _ => None,
    }
}

/// The PostgreSQL name for a relation kind, used in error details.
fn relation_kind_name(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "table",
        RelKind::Index => "index",
        RelKind::Sequence => "sequence",
        RelKind::ToastTable => "TOAST table",
        RelKind::View => "view",
        RelKind::MaterializedView => "materialized view",
        RelKind::CompositeType => "composite type",
        RelKind::ForeignTable => "foreign table",
        RelKind::PartitionedTable => "partitioned table",
        RelKind::PartitionedIndex => "partitioned index",
    }
}

/// Strips the single quotes the parser keeps in a raw option value.
fn unquote_option(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        value[1..value.len() - 1].replace("''", "'")
    } else {
        value.to_owned()
    }
}

fn parse_option_bool(name: &str, value: &str) -> Result<bool, DbError> {
    match unquote_option(value).to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        other => Err(DbError::new(
            "22023",
            format!("invalid value for parameter \"{name}\": \"{other}\""),
        )),
    }
}

fn format_publication_array(publications: &[String]) -> String {
    format!("{{{}}}", publications.join(","))
}

fn parse_publication_array(text: &str) -> Vec<String> {
    text.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Operation flags of a publication.
struct PublicationOptions {
    insert: bool,
    update: bool,
    delete: bool,
    truncate: bool,
    via_root: bool,
}

impl PublicationOptions {
    fn parse(options: &[RawOption]) -> Result<Self, DbError> {
        let mut parsed = Self {
            insert: true,
            update: true,
            delete: true,
            truncate: true,
            via_root: false,
        };
        for option in options {
            match option.name.as_str() {
                "PUBLISH" => {
                    let value = option.value.as_deref().ok_or_else(|| {
                        DbError::new("42601", "PUBLISH requires a value".to_owned())
                    })?;
                    let value = unquote_option(value);
                    let mut insert = false;
                    let mut update = false;
                    let mut delete = false;
                    let mut truncate = false;
                    for operation in value.split(',') {
                        match operation.trim().to_ascii_lowercase().as_str() {
                            "insert" => insert = true,
                            "update" => update = true,
                            "delete" => delete = true,
                            "truncate" => truncate = true,
                            other => {
                                return Err(DbError::new(
                                    "42601",
                                    format!(
                                        "unrecognized value for publication option \"publish\": \"{other}\""
                                    ),
                                ));
                            }
                        }
                    }
                    parsed.insert = insert;
                    parsed.update = update;
                    parsed.delete = delete;
                    parsed.truncate = truncate;
                }
                "PUBLISH_VIA_PARTITION_ROOT" => {
                    let value = option.value.as_deref().ok_or_else(|| {
                        DbError::new("42601", "PUBLISH_VIA_PARTITION_ROOT requires a value")
                    })?;
                    parsed.via_root = parse_option_bool("publish_via_partition_root", value)?;
                }
                other => {
                    return Err(DbError::new(
                        "42601",
                        format!(
                            "unrecognized publication parameter: \"{}\"",
                            other.to_ascii_lowercase()
                        ),
                    ));
                }
            }
        }
        Ok(parsed)
    }
}

/// Connection settings of a subscription.
struct SubscriptionOptions {
    enabled: bool,
    slot_name: String,
    synchronous_commit: String,
}

impl SubscriptionOptions {
    fn parse(options: &[RawOption]) -> Result<Self, DbError> {
        let mut parsed = Self {
            enabled: true,
            slot_name: String::new(),
            synchronous_commit: "off".to_owned(),
        };
        for option in options {
            match option.name.as_str() {
                "ENABLED" => {
                    let value = option.value.as_deref().unwrap_or("true");
                    parsed.enabled = parse_option_bool("enabled", value)?;
                }
                "SLOT_NAME" => {
                    parsed.slot_name = unquote_option(option.value.as_deref().unwrap_or_default());
                }
                "SYNCHRONOUS_COMMIT" => {
                    parsed.synchronous_commit =
                        unquote_option(option.value.as_deref().unwrap_or("off"));
                }
                "CONNECT"
                | "CREATE_SLOT"
                | "COPY_DATA"
                | "BINARY"
                | "STREAMING"
                | "TWO_PHASE"
                | "DISABLE_ON_ERROR"
                | "PASSWORD_REQUIRED"
                | "RUN_AS_OWNER"
                | "ORIGIN"
                | "FAILOVER"
                | "RETAIN_DEAD_TUPLES"
                | "MAX_RETENTION_DURATION" => {
                    if let Some(value) = &option.value {
                        let _ = parse_option_bool(&option.name.to_ascii_lowercase(), value);
                    }
                }
                other => {
                    return Err(DbError::new(
                        "42601",
                        format!(
                            "unrecognized subscription parameter: \"{}\"",
                            other.to_ascii_lowercase()
                        ),
                    ));
                }
            }
        }
        if parsed.slot_name.is_empty() {
            parsed.slot_name = String::new();
        }
        Ok(parsed)
    }
}
