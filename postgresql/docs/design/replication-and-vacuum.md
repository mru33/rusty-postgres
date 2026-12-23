# Replication and vacuum

This chapter documents `rusty_replication` (physical and logical streaming,
slots, publications and subscriptions, pgoutput, apply) and `rusty_vacuum`
(the vacuum driver, freeze and wraparound protection, index vacuum, rewrite,
autovacuum and reporting).

Both crates are `#![forbid(unsafe_code)]`, `std`-only, with no third-party
runtime dependencies (`rusty_replication/src/lib.rs`, `rusty_vacuum/src/lib.rs`).

# Part A - Replication

## 1. Wire protocol and commands

Replication commands ride ordinary v3 simple-query framing; streaming uses
`CopyData` in both directions (`rusty_replication/src/protocol.rs`). One
message is capped at `MAX_REPLICATION_MESSAGE = 16 MiB`.

Commands (`ReplicationCommand`): `IdentifySystem`, `CreatePhysicalSlot`,
`CreateLogicalSlot`, `DropReplicationSlot`, `StartReplication`,
`TimelineHistory`, `StartLogicalReplication`, `BaseBackup`. Parsing is
case-insensitive and round-trips through `to_sql`/`parse`. LSNs are `X/Y` hex
with each half fitting `u32` (`parse_lsn`).

Primary-to-standby messages: `RowDescription`, `DataRow`, `CommandComplete`,
`ReadyForQuery`, `CopyBoth`, `CopyOut`, `CopyDone`, `XLogData`, `Keepalive`,
`ParameterStatus`, `BackendKeyData`, `ErrorResponse`.

```
XLogData = 'w' + start LSN (u64 BE) + WAL end (u64 BE)
              + send time (i64 BE) + raw WAL bytes
Keepalive = 'k' + WAL end + time + reply-requested byte
```

Standby-to-primary messages:

```
StatusUpdate        'r' + write/flush/apply LSN + client time + reply flag
                    (STANDBY_STATUS_UPDATE_LEN = 34)
HotStandbyFeedback  'h' + xmin/epoch + catalog_xmin/epoch
                    (HOT_STANDBY_FEEDBACK_LEN = 17)
```

`TIMELINE_HISTORY` replies are `CopyOutResponse` + one `CopyData` +
`CopyDone`. Times use PostgreSQL's 2000 epoch
(`POSTGRES_EPOCH_OFFSET_MICROS = 946_684_800_000_000`).

## 2. WAL sender and receiver

`WalSender` (`rusty_replication/src/wal_sender.rs`) reads records from
`rusty_wal::WalReader` at its position in chunks bounded by
`max_chunk_bytes` (default 64 KiB); an oversized record is sent whole.

When `position >= wakeup.end()` it waits on `WalWakeup` (mutex plus condvar)
for up to `DEFAULT_WAIT_TIMEOUT = 500 ms` rather than spinning.

Feedback is monotonic: `apply_feedback` max-merges write/flush/apply and
`confirmed_flush`, so stale reports never regress. `keepalive` clears
`reply_due` and consumes `want_reply`. `WalChunk::raw_bytes` re-encodes records
rather than retaining the original bytes.

`WalReceiver<R: Read, W: Write>` (`wal_receiver.rs`) is transport-generic. It
sends commands (`request_slot`, `request_drop_slot`, `request_logical_slot`,
`request_start`, `request_timeline_history`) and processes primary messages.
`process_next` decodes each `XLogData` record by record, appends to local WAL,
flushes, then advances write/flush/apply LSN together (there is no separate
apply stage). Status updates go out every `DEFAULT_STATUS_INTERVAL = 10` data
messages or on a keepalive reply request. States: `Streaming`, `Promoted`,
`Stopped`.

Timeline handling:

- `switch_timeline` refuses to move backwards, is a no-op on the current
  timeline, and writes a history stub via `TimelineHistory::write_stub`.
- `promote` ends streaming, writes `<tli>.history` with the current write LSN
  as switchpoint, increments the timeline, and returns `TimelineOverflow` at
  `u32::MAX`.

## 3. Base backup

`perform_base_backup` (`rusty_replication/src/basebackup.rs`) is a local subset
only: it copies the data directory, pins the WAL range
`[checkpoint_lsn, end_lsn)`, and writes `backup_label` and `tablespace_map`.
Network transfer and tar output are explicitly left to callers.

`SKIPPED_TOP_LEVEL` excludes `pg_wal`, `pg_replslot`, `pg_stat_tmp`,
`pg_dynshmem`, `postmaster.pid`, `postmaster.opts`, `backup_label` and
`tablespace_map`; `.tmp` and `.DS_Store` are skipped at every level.

A target inside the data directory, or one already containing `backup_label`,
is rejected. A missing WAL segment in the consistent range is `Corrupt`.

`backup_label` records start WAL location/file, checkpoint location,
`BACKUP METHOD: streamed`, `BACKUP FROM: primary`, start time, label and start
timeline. With the `WAL` option, `wal_stream` is assembled by slicing from the
checkpoint offset in the first segment to the end-LSN offset in the last.

## 4. Synchronous replication

`rusty_replication/src/sync.rs`:

```
SyncRepConfig { quorum, use_priority, timeout }   DEFAULT_SYNC_TIMEOUT = 5 s
report_flush(standby, lsn)   monotonic
satisfied_lsn():
  quorum   -> quorum-th highest flush LSN (needs >= quorum standbys)
  priority -> highest-priority standby's flush LSN (ties by standby id)
wait_for_flush(target) -> blocks on a condvar, else SyncRepTimeout { target }
```

Unknown standby ids are `Config` errors. There is no parser for PostgreSQL's
`synchronous_standby_names` syntax (`FIRST n (...)`, `ANY n (...)`) and no link
from the coordinator to `WalSender`: the policy is supplied programmatically.

## 5. Logical replication

### 5.1 Decoding contract

The decoder consumes WAL records: `HEAP_RMID` heap records become row changes,
and `LOGICAL_RMID = 240` control records delimit transactions and metadata
(`rusty_replication/src/logical_decoder.rs`).

Control payloads are self-describing: magic `0x4C57`, version 1, a kind byte,
little-endian fields. Limits: `MAX_LOGICAL_STRING = 1 MiB`,
`MAX_LOGICAL_COLUMNS = 1600`, `MAX_SUBXACT_DEPTH = 64`.
Kinds 1-17 cover Begin/Commit/Abort, subtransaction commit/abort, Origin,
Relation, Type, Message, Truncate, CatalogChange, Prepare/CommitPrepared/
RollbackPrepared, Subprepare and RollbackToSavepoint.

There is no output-plugin trait: `LogicalWalSender` constructs a concrete
`LogicalDecoder`. The contract is that the most recent `Relation` record names
the relation for following heap records.

Changes are buffered per top-level xid in a `BTreeMap` and released on commit;
aborted xids and subxacts are discarded; subxact chains resolve with the depth
cap. Catalog changes invalidate the relation cache.

`confirmed_flush_lsn` advances to the commit end LSN; `xmin` is the oldest
pending xid (0 if none); `catalog_xmin` is `xmin` only when relation/type
metadata is cached.

### 5.2 pgoutput message format

`PgOutputMessage` (`rusty_replication/src/pgoutput.rs`) tags:

| tag | message | tag | message |
|---|---|---|---|
| `B` | Begin | `S`/`E` | StreamStart/Stop |
| `C` | Commit | `c`/`A` | StreamCommit/Abort |
| `O` | Origin | `p` | StreamPrepare |
| `R` | Relation | `b`/`P`/`K`/`r` | two-phase begin/prepare/commit/rollback |
| `Y` | Type | `I` | Insert |
| `U` | Update | `D` | Delete |
| `T` | Truncate | `M` | Message |
| `q` | Sequence | | |

Tuple column markers are `n` null, `u` unchanged TOAST, `t` text, `b` binary;
`MAX_TUPLE_COLUMNS = 1600`. Old tuples are `K` (key only) or `O` (full row).
Relation columns carry flags, name, type OID and typmod;
`COLUMN_FLAG_KEY = 1`. Truncate options are `TRUNCATE_CASCADE = 1` and
`TRUNCATE_RESTART_IDENTITY = 2`.

`decode` rejects trailing bytes; `decode_prefix` returns
`(message, consumed)`; `decode_many` splits concatenated messages from one
`XLogData`; `encode_framed`/`decode_framed` wrap messages in `CopyData` (`'d'`).

### 5.3 Publications and subscriptions

`Publication` (`publication.rs`) has global operation flags plus per-table
`PublicationTable { relation_id, columns, insert, update, delete, truncate }`;
`allows` is the global flag AND the table flag. `column_filter` returns `None`
both for “all columns” and “not published”; `allows` disambiguates.
`any_allows` and `published_columns` handle multiple publications (the union
of column lists; `None` if any allowing publication sends all columns).

Catalog: one file `publications`, magic `RPPUB001`, version 1, CRC32C trailer,
atomic temp-file rename (`PublicationCatalog::save_all`).

`Subscription { name, conninfo, publications, slot_name, enabled, origin }`
(`subscription.rs`) with limits `MAX_SUBSCRIPTION_NAME_LEN = 63`,
`MAX_CONNINFO_LEN = 64 KiB`, `MAX_PUBLICATIONS = 1024`,
`MAX_ORIGIN_LEN = 255`. Catalog: `subscriptions`, magic `RPSUB001`, version 1,
CRC32C, atomic replace. `create_subscription` and `alter_subscription_refresh`
are documented local stubs: they persist catalog state only.

### 5.4 Slots

`ReplicationSlot { name, kind, plugin, restart_lsn, confirmed_flush_lsn,
catalog_xmin, xmin, active_pid }`, with `SlotKind::{Physical, Logical}`
(`slot.rs`).

- Persistence is one CRC-checked file per slot under a caller-supplied
  directory; magic `RPSLOT01`, `SLOT_VERSION = 2` (v1 accepted).
- Slot names are `[a-z0-9_]`, at most 63 characters; plugin names at most 64.
- Writes go to `.<name>.tmp`, `sync_all`, then rename.
- `active_pid` reserves a slot; pid 0 is rejected and dropping an active slot
  is refused.
- LSN fields are monotonic: `advance_restart`, `advance_confirmed_flush` and
  `maintain` reject regression; `maintain` replaces `catalog_xmin`/`xmin` with
  the decoder's current view.
- `wal_segments_to_retain` returns segments from `restart_lsn` through
  `end_lsn`; `prune_wal` deletes only files named as 24-hex-digit segments of
  the matching timeline.

## 6. Apply side

### 6.1 Logical client

`LogicalReplicationClient<S: ApplySink>` (`logical_client.rs`) handles
pgoutput messages directly: it caches Relation/Type, tracks `current_xid`,
`origin`, `applied_lsn`, per-commit origins, and counters.

Sink hooks: `begin`, `apply`, `commit`, `commit_at`, `relation`, `truncate`,
`conflict`. A commit without begin, a change before its Relation, or a tuple
wider than its relation is a `Protocol` error.

Streamed transactions are buffered per xid; past `DEFAULT_SPILL_THRESHOLD =
8 MiB` they spill to `rusty_replication_stream_<pid>_<id>.spill`. On
`StreamCommit` they replay through the sink inside one begin/commit; on abort
they are discarded.

Prepared transactions: with `with_prepared_transactions(true)` the
`BeginPrepare ... Prepare` sequence is deferred until `CommitPrepared`;
otherwise it applies immediately.

`OriginFilter` accepts `any`, `none` or a name.

### 6.2 Client apply sink

`ClientApplySink` (`client_apply.rs`) executes parameterized SQL through
`rusty_client::Client`: INSERT with `$n` placeholders, UPDATE/DELETE keyed by
`IS NOT DISTINCT FROM`, TRUNCATE as one multi-table statement.

Conflict classification: `23505` unique violation, `42P01` missing relation,
`42703` missing column, otherwise `Other`.

Strategies:

- `Error`: abort.
- `Skip`: report and continue.
- `LastWriteWins`: retry once only when the incoming commit time is newer
  (ties keep local).
- `Apply { retries, backoff }`: retry with linear `backoff * attempt`.

Sequence changes run `SELECT setval($1::regclass, $2, true)`; logical messages
need no SQL.

### 6.3 Parallel apply

`ParallelApply::start` spawns `max_parallel_apply_workers` std threads, each
with its own sink from a factory (`parallel_apply.rs`).

`submit` derives `DependencyKey`s (`Relation(oid)` by default, or
`Row { relation_id, values }` after `set_primary_key`), records predecessor
sequence numbers, and spills transactions when over `worker_memory_budget` or
`queue_byte_budget`.

A worker dequeues the first entry whose dependencies are complete and whose
synchronous-worker cap (`max_sync_workers`) is not exceeded
(`QueueState::runnable_index`).

Apply horizon: `applied_end` is keyed by sequence, and `confirmed_flush`
advances only through the contiguous prefix starting at `next_report`, so an
early commit never hides an earlier unfinished transaction (`Shared::finish`).

Transactions sharing a dependency key serialize in ascending commit order;
disjoint keys run concurrently. There is no lock-based deadlock detector:
dependencies only point to earlier sequence numbers, so the wait graph is
acyclic by construction.

`wait_for_lsn` returns `SyncRepTimeout` on timeout and the first worker error
otherwise; `drain` uses `DEFAULT_APPLY_TIMEOUT = 5 s`; `shutdown` drains,
joins and deletes leftover spills. The spill format is magic `PAY1`,
length-prefixed changes and truncations, and a CRC32C trailer.

`ParallelApplySink` buffers one transaction and submits it on `commit_at`; it
rejects a commit whose xid differs from the buffered one.

# Part B - Vacuum

## 7. Driver phases

`VacuumDriver::run` (`rusty_vacuum/src/driver.rs`) performs:

1. a heap pass: mark `LP_DEAD`, freeze, collect dead TIDs, update the FSM;
2. an index step (`vacuum_indexes_parallel`);
3. a second heap pass: `prune_page`, defragment, rebuild the visibility map,
   rewrite the FSM;
4. optional tail truncation;
5. optional TOAST cleanup;
6. horizon advance;
7. optional analyze.

`VacuumOptions` defaults: `freeze_min_age = 50_000_000`,
`relfrozenxid = FIRST_NORMAL`, `truncate = true`, `analyze = false`,
`dead_tid_budget = 0` (unlimited), `aggressive_freeze = false`,
`scan_workers = 1`, `vacuum_toast = true`.

`vacuum()` is lazy vacuum with no indexes; `vacuum_with_indexes` and
`vacuum_with_indexes_parallel` add the index step.

Tail truncation keeps blocks through the last non-empty page; truncated pages
are removed from the FSM and visibility map and counted in `pages_truncated`
and `bytes_reclaimed`.

## 8. Scan, liveness and dead TIDs

`heap_pass_range` (`scan.rs`) visits pages, skips `LP_UNUSED`/`LP_REDIRECT`,
records `LP_DEAD`, marks newly dead items `LP_DEAD`, freezes eligible tuples
and tracks `oldest_unfrozen`.

Freeze rules:

- normal: committed xmin and `horizon.can_freeze(xmin)`;
- aggressive: committed, not the current xid, not in progress, and older than
  `snapshot.xmax` (`aggressive_freeze_candidate`).

`tuple_dead_with` (`liveness.rs`): aborted xmin is dead; in-progress or
sub-committed xmin is live; a committed xmax older than `oldest_xmin` is dead;
the current xid and an in-progress xmax keep the tuple.

The parallel heap pass is two-stage because `Clog` is single-writer and not
shareable: workers collect referenced xids, the coordinator resolves them once
into a `StatusMap`, then workers scan disjoint block ranges with their own
`PageStore` (`parallel_heap_pass`).

`DeadTidStore` (`dead_tids.rs`) enforces a byte budget with
`ENTRY_SIZE = size_of::<IndexTid>() + 24 = 32`. Over budget it appends raw
little-endian `u64`s to a spill file and clears memory; `finish` merges, sorts,
dedups and deletes the spill. The spill file has no header or checksum.
`DeadTids` is a sorted vector with binary-search `contains`.

## 9. Freeze horizon and wraparound

`VacuumHorizon` (`horizon.rs`) wraps `rusty_mvcc::FreezeHorizon` plus
`relfrozenxid`; `xid_age` is wrapping subtraction. `advance(oldest_unfrozen)`
moves `relfrozenxid` forward only; with no surviving unfrozen tuple it falls
back to the horizon's oldest xmin; special xids are ignored.
`wraparound_protection_needed(now, max_age)` is
`xid_age(relfrozenxid, now) >= max_age`.

`plan_freezing` (`freeze.rs`) computes per-table plans from `SnapshotRegistry`
plus `RelationFrozenXid` via `rusty_mvcc::FreezePlan::compute`, returning
`None` when no snapshot is registered. `TableFreezePlan::apply` writes
`relfrozenxid`/`relminmxid` to a `FreezeCatalog`, never backwards;
`MemoryFreezeCatalog` is the in-memory implementation.

`WraparoundConfig` (`wraparound.rs`) defaults:

```
warn_age          1_000_000_000
emergency_age     1_500_000_000
refuse_writes_age 1_800_000_000
max_age           2_000_000_000
```

`validate` enforces `warn < emergency < refuse <= max`. States are
`Normal < Warning < Emergency < RejectWrites`; `WraparoundGuard::check_write`
refuses with `WraparoundError` carrying SQLSTATE `54000`
(`SQLSTATE_PROGRAM_LIMIT_EXCEEDED`).
`VacuumOptions::with_wraparound_guard` turns on aggressive freeze at emergency
or above.

## 10. Index vacuum

`IndexVacuum` (`index_vacuum.rs`): `index_kind`, `vacuum(dead, key_hints)`,
`entry_count` (default 0). `IndexTid` packs `(block << 16) | offset`;
`heap_tid` unpacks it.

- B-tree scans its full key range and deletes entries whose TID is dead.
- Hash probes `key_hints` and deletes matching dead TIDs.
- GIN's `vacuum` is a documented stub returning `IndexError::Unsupported`
  because GIN has its own entry point.

`vacuum_indexes_parallel` splits indexes into contiguous chunks across scoped
threads (workers clamped to the index count) and returns per-index stats in
index order; a worker panic becomes `Config`.

## 11. Visibility

`page_all_visible` (`liveness.rs`): a page is all-visible when there are no
redirect stubs, every unfrozen xmin is committed and any xmax is aborted; an
empty page counts as visible.

`index_only_scan` (`visibility.rs`) classifies index entries by whether their
heap block is all-visible, counting `index_only_hits` and `heap_fetches`.

The driver builds a fresh in-memory `VisibilityMap::new()`, sets or clears each
block, and returns it in `VacuumOutcome`; it is **not** loaded from or written
to the `.vm` fork.

## 12. Rewrite and full vacuum

`rewrite_table` (`rewrite.rs`) compacts visible rows into a `.rewrite` shadow
and swaps files; `full_vacuum` also truncates TOAST and rebuilds indexes.

The swap is journaled: a `.swap` marker, old files moved to `.old`, the shadow
installed with the main relation renamed last, then a directory fsync.
`recover_relation_swap` completes or rolls back an interrupted swap.
Swapped forks are `["", ".fsm", ".toast", ".toast.idx"]`, `SWAP_STEPS = 8`.

`OnlineRewrite` does a non-blocking initial copy, `catch_up` reconciliation,
and `commit` under a documented exclusive-lock window; `Drop` removes an
unfinished shadow.

`rebuild_indexes` builds each index at `.rebuild` and renames it over the old
file; only B-tree and hash are supported, others are `Config` errors.

TOAST: after pruning, the driver collects external TOAST ids from surviving
`LP_NORMAL` tuples and calls `vacuum_toast`, which opens the `*.toast` fork,
removes unreferenced values, compacts pages and flushes the toast index
(`toast_vacuum.rs`).

## 13. Autovacuum, bloat, progress, verbose output

`AutoVacuumConfig` defaults: naptime 60 s, vacuum threshold 50 / scale 0.2,
analyze 50 / 0.1, insert 1000 / 0.1, freeze max age 200,000,000, max workers 3,
cost delay 0 (`autovacuum.rs`).

Thresholds are `base + scale_factor * live_tuples`; `actions_for` returns them
ordered Vacuum, Freeze, Analyze.

`run_once` evaluates every catalog table with per-table reloptions merged over
the global config, consults `VacuumScheduler::request_worker`, enqueues, writes
stats back through `CatalogProvider::update_stats`, and starts workers if
anything was queued.

Workers are std threads waiting on a condvar for at most `naptime`; the queue
is FIFO; shutdown is an `AtomicBool` plus `notify_all`.

`estimate_bloat` (`bloat.rs`) walks the heap classifying items with the same
liveness rules, summing payload and free bytes; percentages use
`total_bytes = blocks * PAGE_SIZE`.

`VacuumProgress` (`progress.rs`) uses atomics: phase
(`ScanningHeap → VacuumingIndexes → TruncatingHeap → Done`), heap blocks
total/done, index total/done, dead TIDs, dead bytes; `snapshot()` can be read
from another thread. The driver calls `begin_heap`, `finish_heap`,
`begin_indexes`, `index_finished`, `record_dead` and `set_phase`, but never
`heap_block_done` during the scan, so `heap_blocks_done` jumps to total at
`finish_heap`.

`VerboseReport` (`verbose.rs`) accumulates PostgreSQL-style `INFO:`/`DETAIL:`
lines (heap scan, nonremovable versions, oldest xmin, index summary, newly
usable pages, truncation) in call order.

`VacuumStatement::parse` (`statement.rs`) accepts parenthesized or legacy
option words, `ANALYSE` as `ANALYZE`, and an optional table plus analyze column
list. `apply_to` propagates only `analyze` and `aggressive_freeze`; `FULL`,
`DISABLE_PAGE_SKIPPING` and `SKIP_LOCKED` are parsed but not applied by the
driver.

## 14. Error taxonomy

`ReplicationError` (`rusty_replication/src/error.rs`): `Io`, `Protocol`,
`TooLarge { len, max }`, `Corrupt`, `Wal`, `PgWire`, `InvalidName`,
`SlotNotFound`, `SlotExists`, `PublicationNotFound`, `SubscriptionNotFound`,
`SubscriptionExists`, `ApplyConflict { relation_id, kind, reason }`, `Client`,
`SlotActive { name, pid }`, `InvalidLsn`, `TimelineOverflow`,
`SyncRepTimeout { target }`, `Timeout { waited }`,
`Server { severity, code, message }`, `Config`. `is_corrupt()` is true only for
`Corrupt`.

`VacuumError` (`rusty_vacuum/src/error.rs`): `Heap`, `Mvcc`, `Storage`, `Wal`,
`Index`, `Config(String)`; `io::Error` is wrapped as `Storage(StorageError::Io)`.

## 15. Concurrency and durability rules

- Slot, publication and subscription catalogs are written to a temp file,
  `sync_all`ed, then renamed; publication and subscription catalogs also carry
  CRC32C.
- LSN positions are monotonic everywhere: sender feedback, receiver status,
  slot advances, decoder confirmed flush.
- Waiting uses condvars with deadlines, never polling: `WalWakeup`,
  `SyncRepCoordinator`, `ParallelApplyHandle`, autovacuum workers.
- Parallel apply ordering is enforced by dependency keys plus a contiguous
  prefix apply horizon.
- Relation swaps are crash-safe through a journal marker and directory fsync:
  either the old or the new relation survives.
- Heap-scan parallelism avoids sharing the single-writer `Clog` by
  pre-resolving statuses.

## 16. Security properties

- Both crates are safe Rust.
- Every decoded replication message validates lengths and trailing bytes;
  the message cap is 16 MiB and tuple columns are capped at 1600.
- Slot names, subscription names, connection strings and publication lists are
  length- and character-validated.
- Slot, publication and subscription files carry magic, version and CRC and
  are rejected when damaged.
- Logical apply builds parameterized SQL (`$n`, `IS NOT DISTINCT FROM`) rather
  than interpolating values, which prevents injection from replicated data.
- `MAX_LOGICAL_STRING` bounds metadata allocations.
- The vacuum swap journal ensures a crash cannot lose both relation versions.

## 17. Complexity notes

| operation | cost |
|---|---|
| message codec | O(payload) |
| WAL chunk | O(records), bounded by chunk size |
| slot list | O(files) with full CRC verification |
| slot mutation | read-decode-write-rename |
| logical decode buffer | O(log pending xids) per change |
| subxact chain | capped at 64 |
| publication filter | O(publications x tables + tables x columns) |
| stream buffer | O(bytes) memory then disk |
| parallel apply submit | O(changes x key lookup + sort) |
| worker dequeue | O(queue) worst case |
| sync quorum | O(S log S) |
| heap vacuum pass | O(blocks) |
| parallel heap pass | O(blocks) + O(X log X) status resolution + O(blocks) |
| dead TID store | O(log n) insert, O(total log total) merge |
| B-tree index vacuum | O(entries) |
| rewrite | O(rows) scan + insert, O(rows) catch-up |
| bloat estimate | O(blocks) |
| autovacuum pass | O(tables) |

## 18. Known gaps

- **No replication server/connection loop** in `rusty_replication`;
  `WalReceiver` is generic over `Read`/`Write`, and `stream.rs` is an in-memory
  duplex used only in tests (`rusty_replication/src/lib.rs`,
  `rusty_replication/src/stream.rs`).
- **`BASE_BACKUP` is local-only**: no tar, no network transfer, `fast` and
  `max_rate` are unused, and no checkpoint is taken
  (`rusty_replication/src/basebackup.rs`).
- **`TIMELINE_HISTORY` has codecs but no serving path in `WalSender`**
  (`rusty_replication/src/protocol.rs`).
- **`synchronous_standby_names` is not parsed**, and the sync policy is not
  connected to `WalSender` (`rusty_replication/src/sync.rs`).
- **Logical protocol versions disagree**: command parsing rejects anything but
  version 1, while `LogicalWalSender::start` accepts 1..=4
  (`rusty_replication/src/protocol.rs`,
  `rusty_replication/src/logical_sender.rs`).
- **No output-plugin trait**; the only decoder is `LogicalDecoder`.
- **Slot state is one file per slot** with no separate snapshot/state subfile;
  `pg_replslot` appears only as a test directory and a backup skip entry.
- **Subscription creation and refresh persist metadata only**; they create no
  remote slots or connections (`subscription.rs`).
- **Parallel apply has no deadlock detector or lock manager**; correctness
  rests on acyclic dependency keys.
- **GIN vacuum through `IndexVacuum` is a stub**
  (`rusty_vacuum/src/index_vacuum.rs`).
- **The visibility map is rebuilt in memory but not read from or written to
  the `.vm` fork** (`rusty_vacuum/src/driver.rs`).
- **`VACUUM FULL` is a separate rewrite path**; the driver never consults
  `VacuumStatement::needs_rewrite` (`rusty_vacuum/src/statement.rs`,
  `rusty_vacuum/src/driver.rs`).
- **`DISABLE_PAGE_SKIPPING` and `SKIP_LOCKED` are parsed but not applied**
  (`rusty_vacuum/src/statement.rs`).
- **Autovacuum workers do not invoke `VacuumDriver`**: they dequeue, sleep for
  `cost_delay` and record completion; they do not vacuum, analyze or freeze
  (`rusty_vacuum/src/autovacuum.rs:worker_loop`).
- **Progress `heap_blocks_done` is never incremented by the scan**
  (`rusty_vacuum/src/driver.rs`, `rusty_vacuum/src/progress.rs`).
- **Dead-TID spill files have no magic or checksum**, unlike other persisted
  formats (`rusty_vacuum/src/dead_tids.rs`).
