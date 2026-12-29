//! Server-side provider for the statistics and catalog helper functions.
//!
//! The function registry evaluates statistics reset functions, row-returning
//! `pg_stat_get_*` helpers, `pg_lock_status()`, `pg_prepared_xact()`,
//! `pg_partition_tree()`, sequence metadata helpers, index property inquiries
//! and `pg_last_committed_xact()` against the live state captured here for one
//! engine request.

use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_catalog::{Catalog, Oid};
use rusty_funcs::{FuncError, Registry, RelationRef, StatHelperRequest};
use rusty_txn::SharedTransactions;
use rusty_types::catalog::Xid;
use rusty_types::datetime::TimestampTz;
use rusty_types::datum::Datum;

use crate::ddl::DdlState;
use crate::stats::{BuiltinKind, StatsHandle};
use crate::system_views::pg_prepared_xacts_rows;

/// Seconds between the Unix epoch and the PostgreSQL epoch (2000-01-01).
const POSTGRES_EPOCH_UNIX_SECONDS: i64 = 946_684_800;

/// Live engine state visible to the helper provider during one statement.
pub(crate) struct StatHelperState {
    pub(crate) stats: StatsHandle,
    pub(crate) catalog: Arc<Catalog>,
    pub(crate) ddl: Arc<DdlState>,
    pub(crate) transactions: Arc<SharedTransactions>,
    pub(crate) last_committed_xact: Option<(u32, i64)>,
}

/// Returns the current time in microseconds since the PostgreSQL epoch.
pub(crate) fn now_pg_micros() -> i64 {
    let unix_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_micros() as i128);
    let micros = unix_micros - i128::from(POSTGRES_EPOCH_UNIX_SECONDS) * 1_000_000;
    i64::try_from(micros).unwrap_or(0)
}

impl StatHelperState {
    /// Evaluates one helper request against the captured server state.
    pub(crate) fn evaluate(&self, request: &StatHelperRequest) -> Result<Datum, FuncError> {
        match request {
            StatHelperRequest::Reset => {
                self.stats.reset();
                Ok(Datum::Null)
            }
            StatHelperRequest::ResetTable(oid) => {
                self.stats.reset_table(*oid);
                Ok(Datum::Null)
            }
            StatHelperRequest::ResetFunction(oid) => {
                let name = self.function_name(*oid);
                self.stats.reset_function(*oid, name.as_deref());
                Ok(Datum::Null)
            }
            StatHelperRequest::ResetShared(target) => self.reset_shared(target.as_deref()),
            StatHelperRequest::ResetSlru(_target) => {
                self.stats.reset_shared_group("slru");
                Ok(Datum::Null)
            }
            StatHelperRequest::ResetReplicationSlot(target) => match target {
                None => Ok(Datum::Null),
                Some(name) => Err(FuncError::Runtime {
                    sqlstate: "22023",
                    message: format!("replication slot \"{name}\" does not exist"),
                }),
            },
            StatHelperRequest::ResetSubscriptionStats(subid) => match subid {
                None => Ok(Datum::Null),
                Some(0) => Err(FuncError::Runtime {
                    sqlstate: "22023",
                    message: "invalid subscription OID 0".to_owned(),
                }),
                Some(_) => Ok(Datum::Null),
            },
            StatHelperRequest::ResetBackendStats(_pid) => Ok(Datum::Null),
            StatHelperRequest::GetActivity(pid) => {
                let rows = self.stats.rows_for(BuiltinKind::Activity);
                let rows = rows
                    .into_iter()
                    .filter(|row| match pid {
                        None => true,
                        Some(pid) => row.get(2).and_then(datum_i32) == Some(*pid),
                    })
                    .collect();
                Ok(composite_rows(rows))
            }
            StatHelperRequest::GetArchiver => {
                Ok(composite_rows(self.stats.rows_for(BuiltinKind::Archiver)))
            }
            StatHelperRequest::GetIo => Ok(composite_rows(self.stats.rows_for(BuiltinKind::Io))),
            StatHelperRequest::GetWal => Ok(composite_rows(self.stats.rows_for(BuiltinKind::Wal))),
            StatHelperRequest::GetWalReceiver => Ok(composite_rows(
                self.stats.rows_for(BuiltinKind::WalReceiver),
            )),
            StatHelperRequest::GetWalSenders => Ok(empty_rows()),
            StatHelperRequest::GetSlru => Ok(empty_rows()),
            StatHelperRequest::GetProgressInfo(command) => {
                const COMMANDS: [&str; 6] = [
                    "VACUUM",
                    "ANALYZE",
                    "CLUSTER",
                    "CREATE INDEX",
                    "BASEBACKUP",
                    "COPY",
                ];
                if !COMMANDS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(command.trim()))
                {
                    return Err(FuncError::Runtime {
                        sqlstate: "22023",
                        message: format!("invalid command name: \"{command}\""),
                    });
                }
                Ok(empty_rows())
            }
            StatHelperRequest::GetRecoveryPrefetch => Ok(empty_rows()),
            StatHelperRequest::GetSubscription(subid) => {
                let rows = self.stats.rows_for(BuiltinKind::Subscription);
                let rows = rows
                    .into_iter()
                    .filter(|row| match subid {
                        None => true,
                        Some(subid) => row.first().and_then(datum_u32) == Some(*subid),
                    })
                    .collect();
                Ok(composite_rows(rows))
            }
            StatHelperRequest::GetSubscriptionStats(subid) => {
                let rows = self.stats.rows_for(BuiltinKind::SubscriptionStats);
                let rows = rows
                    .into_iter()
                    .filter(|row| match subid {
                        None => true,
                        Some(subid) => row.first().and_then(datum_u32) == Some(*subid),
                    })
                    .collect();
                Ok(composite_rows(rows))
            }
            StatHelperRequest::GetReplicationSlot(name) => {
                let rows = self.stats.rows_for(BuiltinKind::ReplicationSlots);
                let rows = rows
                    .into_iter()
                    .filter(|row| match name {
                        None => true,
                        Some(name) => row.first().is_some_and(|field| field.to_string() == *name),
                    })
                    .collect();
                Ok(composite_rows(rows))
            }
            StatHelperRequest::GetBackendIo(_pid) => Ok(empty_rows()),
            StatHelperRequest::GetBackendSubxact(pid) => {
                let rows = self
                    .matching_sessions(*pid)
                    .into_iter()
                    .map(|_| vec![Datum::Int4(0), Datum::Bool(false)])
                    .collect();
                Ok(composite_rows(rows))
            }
            StatHelperRequest::GetBackendWal(pid) => {
                let rows = self
                    .matching_sessions(*pid)
                    .into_iter()
                    .map(|_| {
                        vec![
                            Datum::Int8(0),
                            Datum::Int8(0),
                            Datum::Numeric(rusty_types::numeric::Numeric::from_i64(0)),
                            Datum::Int8(0),
                            Datum::Null,
                        ]
                    })
                    .collect();
                Ok(composite_rows(rows))
            }
            StatHelperRequest::LockStatus => {
                Ok(composite_rows(self.stats.rows_for(BuiltinKind::Locks)))
            }
            StatHelperRequest::PreparedXact => Ok(composite_rows(pg_prepared_xacts_rows(
                &self.catalog,
                &self.transactions.prepared,
            ))),
            StatHelperRequest::PartitionTree(reference) => self.partition_tree(reference),
            StatHelperRequest::SequenceParameters(reference) => self.sequence_parameters(reference),
            StatHelperRequest::SequenceData(reference) => self.sequence_data(reference),
            StatHelperRequest::IndexHasProperty { index, property } => {
                self.index_has_property(index, property)
            }
            StatHelperRequest::IndexColumnHasProperty {
                index,
                column,
                property,
            } => self.index_column_has_property(index, *column, property),
            StatHelperRequest::IndexAmHasProperty { am, property } => {
                Ok(index_am_has_property(*am, property))
            }
            StatHelperRequest::IndexAmProgressPhaseName { am, phase } => {
                Ok(index_am_progress_phasename(*am, *phase))
            }
            StatHelperRequest::LastCommittedXact => Ok(self.last_committed_xact_row()),
            StatHelperRequest::SafeSnapshotBlockingPids(pid) => {
                let pids = self.transactions.locks.blocking_pids(*pid);
                Ok(Datum::Array(pids.into_iter().map(Datum::Int4).collect()))
            }
            StatHelperRequest::WaitEvents => {
                let rows = vec![vec![
                    Datum::Text("Client".to_owned()),
                    Datum::Text("ClientRead".to_owned()),
                    Datum::Text("Waiting for a command from the client.".to_owned()),
                ]];
                Ok(composite_rows(rows))
            }
        }
    }

    /// Resolves a function OID to the name used by the statistics table.
    fn function_name(&self, oid: u32) -> Option<String> {
        static BUILTINS: OnceLock<Registry> = OnceLock::new();
        if let Ok(entry) = self.catalog.function_by_oid(Oid::new(oid)) {
            return Some(entry.name.clone());
        }
        BUILTINS
            .get_or_init(Registry::bootstrap)
            .get_by_oid(oid)
            .map(|definition| definition.name.to_owned())
    }

    /// Resets one shared statistics group or every group.
    fn reset_shared(&self, target: Option<&str>) -> Result<Datum, FuncError> {
        const TARGETS: [&str; 8] = [
            "archiver",
            "bgwriter",
            "checkpointer",
            "io",
            "replication_slots",
            "recovery_prefetch",
            "slru",
            "wal",
        ];
        match target {
            None | Some("") => {
                for name in TARGETS {
                    self.stats.reset_shared_group(name);
                }
                Ok(Datum::Null)
            }
            Some(name) => {
                let Some(known) = TARGETS.iter().find(|candidate| **candidate == name) else {
                    return Err(FuncError::Runtime {
                        sqlstate: "22023",
                        message: format!("unrecognized reset target: \"{name}\""),
                    });
                };
                self.stats.reset_shared_group(known);
                Ok(Datum::Null)
            }
        }
    }

    /// Resolves a relation reference to an OID.
    fn resolve_relation(&self, reference: &RelationRef) -> Result<Oid, FuncError> {
        match reference {
            RelationRef::Oid(oid) => Ok(Oid::new(*oid)),
            RelationRef::Name(name) => {
                if let Ok(oid) = name.trim().parse::<u32>() {
                    return Ok(Oid::new(oid));
                }
                crate::engine::relation_oid_in_catalog(&self.catalog, name)
                    .map(Oid::new)
                    .ok_or_else(|| FuncError::Runtime {
                        sqlstate: "42P01",
                        message: format!("relation \"{name}\" does not exist"),
                    })
            }
        }
    }

    /// Returns the live sessions matching `pid`, or every session for `None`.
    fn matching_sessions(&self, pid: Option<i32>) -> Vec<rusty_funcs::SessionStat> {
        let sessions = self.stats.snapshot().sessions;
        match pid {
            None => sessions,
            Some(pid) => sessions
                .into_iter()
                .filter(|session| session.pid == pid)
                .collect(),
        }
    }

    /// Builds the partition tree rooted at the referenced relation.
    fn partition_tree(&self, reference: &RelationRef) -> Result<Datum, FuncError> {
        let oid = self.resolve_relation(reference)?;
        let Ok(root) = self.catalog.relation_by_oid(oid) else {
            return Ok(empty_rows());
        };
        if !root.is_partition() && !root.is_partitioned() {
            return Ok(empty_rows());
        }
        let mut rows = Vec::new();
        self.collect_partition_rows(oid, 0, &mut rows);
        Ok(composite_rows(rows))
    }

    /// Recursively appends preorder partition rows.
    fn collect_partition_rows(&self, oid: Oid, level: i32, rows: &mut Vec<Vec<Datum>>) {
        let Ok(relation) = self.catalog.relation_by_oid(oid) else {
            return;
        };
        let parent = relation
            .parents
            .first()
            .map_or(Datum::Null, |parent| Datum::Oid(parent.value()));
        rows.push(vec![
            Datum::Oid(relation.oid.value()),
            parent,
            Datum::Bool(!relation.is_partitioned()),
            Datum::Int4(level),
        ]);
        let children: Vec<Oid> = self
            .catalog
            .partitions(relation.oid)
            .into_iter()
            .map(|child| child.oid)
            .collect();
        for child in children {
            if child != oid {
                self.collect_partition_rows(child, level + 1, rows);
            }
        }
    }

    /// Builds the `pg_sequence_parameters` row for a sequence.
    fn sequence_parameters(&self, reference: &RelationRef) -> Result<Datum, FuncError> {
        let oid = self.resolve_relation(reference)?;
        let Some(meta) = self.ddl.sequences.get(&oid.value()) else {
            return Err(FuncError::Runtime {
                sqlstate: "XX000",
                message: format!("cache lookup failed for sequence {}", oid.value()),
            });
        };
        let data_type = match meta.data_type {
            rusty_types::oid::OID_INT2 => "smallint",
            rusty_types::oid::OID_INT4 => "integer",
            rusty_types::oid::OID_INT8 => "bigint",
            _ => "bigint",
        };
        let rows = vec![vec![
            Datum::Int8(meta.start),
            Datum::Int8(meta.min_value),
            Datum::Int8(meta.max_value),
            Datum::Int8(meta.increment),
            Datum::Bool(meta.cycle),
            Datum::Int8(meta.cache),
            Datum::Text(data_type.to_owned()),
        ]];
        Ok(composite_rows(rows))
    }

    /// Builds the `pg_get_sequence_data` row: `(last_value, log_cnt,
    /// is_called)`.
    fn sequence_data(&self, reference: &RelationRef) -> Result<Datum, FuncError> {
        let oid = self.resolve_relation(reference)?;
        let row = match self.ddl.sequences.get(&oid.value()) {
            Some(meta) => vec![
                Datum::Int8(meta.last_value),
                Datum::Int8(0),
                Datum::Bool(meta.is_called),
            ],
            None => vec![Datum::Null, Datum::Null, Datum::Null],
        };
        Ok(composite_rows(vec![row]))
    }

    /// Evaluates `pg_index_has_property`.
    fn index_has_property(
        &self,
        reference: &RelationRef,
        property: &str,
    ) -> Result<Datum, FuncError> {
        let oid = self.resolve_relation(reference)?;
        let Ok(index) = self.catalog.index_by_oid(oid) else {
            return Ok(Datum::Null);
        };
        let Some(am) = index_am_name(index.access_method) else {
            return Ok(Datum::Null);
        };
        Ok(index_property(am, property).map_or(Datum::Null, Datum::Bool))
    }

    /// Evaluates `pg_index_column_has_property`.
    fn index_column_has_property(
        &self,
        reference: &RelationRef,
        column: i32,
        property: &str,
    ) -> Result<Datum, FuncError> {
        if column <= 0 {
            return Ok(Datum::Null);
        }
        let oid = self.resolve_relation(reference)?;
        let Ok(index) = self.catalog.index_by_oid(oid) else {
            return Ok(Datum::Null);
        };
        let Some(am) = index_am_name(index.access_method) else {
            return Ok(Datum::Null);
        };
        let key_columns = index.columns.len();
        let total_columns = key_columns + index.include_columns.len();
        let position = column as usize;
        if position > total_columns {
            return Ok(Datum::Null);
        }
        let is_key = position <= key_columns;
        let options = index
            .column_options
            .get(position.saturating_sub(1))
            .copied()
            .unwrap_or_default();
        Ok(column_property(am, is_key, options, property).map_or(Datum::Null, Datum::Bool))
    }

    /// Builds the single row returned by `pg_last_committed_xact()`.
    fn last_committed_xact_row(&self) -> Datum {
        let row = match self.last_committed_xact {
            Some((xid, micros)) => vec![
                Datum::Xid(Xid(xid)),
                Datum::TimestampTz(TimestampTz::from_micros(micros)),
                Datum::Oid(0),
            ],
            None => vec![Datum::Null, Datum::Null, Datum::Null],
        };
        composite_rows(vec![row])
    }
}

/// Formats rows as a `text[]` of composite text elements.
fn composite_rows(rows: Vec<Vec<Datum>>) -> Datum {
    Datum::Array(
        rows.into_iter()
            .map(|fields| Datum::Text(rusty_types::composite::format(&fields)))
            .collect(),
    )
}

/// An empty row array.
fn empty_rows() -> Datum {
    Datum::Array(Vec::new())
}

/// Extracts an `int4`-like datum.
fn datum_i32(value: &Datum) -> Option<i32> {
    match value {
        Datum::Int2(raw) => Some(i32::from(*raw)),
        Datum::Int4(raw) => Some(*raw),
        Datum::Int8(raw) => i32::try_from(*raw).ok(),
        _ => None,
    }
}

/// Extracts an `oid`-like datum.
fn datum_u32(value: &Datum) -> Option<u32> {
    match value {
        Datum::Oid(raw) => Some(*raw),
        Datum::Int4(raw) => u32::try_from(*raw).ok(),
        Datum::Int8(raw) => u32::try_from(*raw).ok(),
        _ => None,
    }
}

/// Resolves the supported index access method names by OID.
fn index_am_name(oid: Oid) -> Option<&'static str> {
    if oid == rusty_catalog::BTREE_AM {
        Some("btree")
    } else if oid == Oid::new(405) {
        Some("hash")
    } else if oid == rusty_catalog::BRIN_AM {
        Some("brin")
    } else {
        None
    }
}

/// Evaluates an index-level property for an index access method.
fn index_property(am: &str, property: &str) -> Option<bool> {
    match property.to_ascii_lowercase().as_str() {
        "clusterable" => Some(am == "btree"),
        "index_scan" => Some(matches!(am, "btree" | "hash")),
        "bitmap_scan" => Some(matches!(am, "btree" | "hash" | "brin")),
        "backward_scan" => Some(matches!(am, "btree" | "hash")),
        _ => None,
    }
}

/// Evaluates a column-level property for an index access method.
fn column_property(
    am: &str,
    is_key: bool,
    options: rusty_catalog::IndexColumnOption,
    property: &str,
) -> Option<bool> {
    match property.to_ascii_lowercase().as_str() {
        "asc" => {
            if is_key {
                Some(am == "btree" && !options.descending)
            } else {
                None
            }
        }
        "desc" => {
            if is_key {
                Some(am == "btree" && options.descending)
            } else {
                None
            }
        }
        "nulls_first" => {
            if is_key {
                Some(am == "btree" && options.nulls_first)
            } else {
                None
            }
        }
        "nulls_last" => {
            if is_key {
                Some(am == "btree" && !options.nulls_first)
            } else {
                None
            }
        }
        "orderable" => Some(is_key && am == "btree"),
        "distance_orderable" | "distance" => Some(false),
        "returnable" => Some(am == "btree"),
        "search_array" => {
            if is_key {
                Some(am == "btree")
            } else {
                None
            }
        }
        "search_nulls" => {
            if is_key {
                Some(matches!(am, "btree" | "brin"))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Evaluates an AM-level property.
fn index_am_has_property(oid: u32, property: &str) -> Datum {
    let Some(am) = index_am_name(Oid::new(oid)) else {
        return Datum::Null;
    };
    let value = match property.to_ascii_lowercase().as_str() {
        "can_order" => Some(am == "btree"),
        "can_unique" => Some(am == "btree"),
        "can_multi_col" => Some(matches!(am, "btree" | "brin")),
        "can_exclude" => Some(matches!(am, "btree" | "hash")),
        "can_include" => Some(am == "btree"),
        _ => None,
    };
    value.map_or(Datum::Null, Datum::Bool)
}

/// Returns the build phase name reported by an index access method.
fn index_am_progress_phasename(oid: u32, phase: i64) -> Datum {
    if index_am_name(Oid::new(oid)) != Some("btree") {
        return Datum::Null;
    }
    let name = match phase {
        1 => "initializing",
        2 => "scanning table",
        3 => "sorting live tuples",
        4 => "sorting dead tuples",
        5 => "loading tuples in tree",
        _ => return Datum::Null,
    };
    Datum::Text(name.to_owned())
}
