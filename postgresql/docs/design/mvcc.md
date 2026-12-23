# MVCC: transactions, snapshots, visibility

This chapter documents `rusty_mvcc`: 32-bit transaction ids, the experimental
64-bit id, snapshots and their registry, the commit log and the generic SLRU,
multixacts, subtransactions, two-phase state, commit timestamps, tuple headers
and visibility, the visibility map, and the freeze horizon.

`rusty_mvcc/src/lib.rs` re-exports the public types. The crate is safe Rust; the
only OS contact is file I/O for the SLRUs.

## 1. Transaction ids

`TransactionId` is a newtype over `u32` (`rusty_mvcc/src/xid.rs`). Its derived
`Ord` is plain numeric order, which is explicitly *not* MVCC order. Reserved
values:

| value | name |
|---|---|
| 0 | `INVALID` |
| 1 | `BOOTSTRAP` |
| 2 | `FROZEN` |
| 3 | `FIRST_NORMAL` |
| `u32::MAX` | `MAX` |

`is_normal()` is `raw >= 3`; `is_special()` is its negation; `is_valid()` only
excludes 0.

Wraparound comparison (`TransactionId::is_older_than`):

```
if both ids are normal:
    (self.wrapping_sub(other) as i32) < 0
else:
    self < other numerically
```

This is correct only while the two ids are less than 2^31 apart. `min`/`max`
use it; `age(now)` is `now - self` wrapping; `next()` skips reserved values,
mirroring PostgreSQL's `TransactionIdAdvance`; `checked_next()` reports
`MvccError::Wrap` at the maximum; `offset(distance)` is an O(distance) loop.

`CommandId` is a separate `u32` newtype with `INVALID = FIRST = 0` and a
wrapping `next`.

XID allocation (`rusty_mvcc/src/xidgen.rs:XidGen`) reserves
`XID_BATCH_SIZE = 64` ids at a time and persists the batch end through a
watermark file **before** handing any out, so reserved ids are skipped, never
reused, after a crash.

## 2. The 64-bit XID prototype

`rusty_mvcc/src/xid64.rs` defines `Xid64(u64)` as
`epoch << 32 | xid`, with `from_parts`, `epoch`, `xid`, `offset`,
`from_xid` (epoch 0), `from_xid_with_epoch` and `next_epoch`. Ordering is raw
`u64` comparison, so it is total and does not depend on a 2^31 window.
`From<Xid64> for TransactionId` keeps only the low 32 bits, which is lossy at
epoch boundaries. `Xid64Gen` is a single `AtomicU64` whose `next_xid` is
`fetch_add(1, AcqRel)`; the epoch increments naturally when the low half wraps.

It is **not wired in**. Outside `xid64.rs` the only reference is the re-export
in `rusty_mvcc/src/lib.rs`. The module documentation states the running system
keeps using `TransactionId`, and that tuple headers, snapshots, CLOG, subtrans
links and multixact members all store 32 bits.

Design trade-off as stated in that documentation: total ordering without the
wraparound window, at the cost of lossy conversions at 32-bit boundaries and an
unchanged on-disk format. The proposed migration path is to widen one layer at
a time: convert on entry to long-lived in-memory structures, carry the epoch
beside them, convert back at tuple boundaries, and only then replace `XidGen`
with `Xid64Gen`.

```
32-bit path today                        64-bit prototype
TransactionId(u32)                       Xid64(u64) = epoch<<32 | xid
is_older_than: 2^31 window                total u64 order
CLOG/subtrans/multixact: 32-bit slots     unchanged on-disk formats
XidGen: AtomicU32 batches                Xid64Gen: AtomicU64
```

## 3. Snapshots

`Snapshot` (`rusty_mvcc/src/snapshot.rs`) holds `xmin`, `xmax`,
`xip: Vec<TransactionId>`, `curcid`, `suboverflowed`, an optional
`Arc<Mutex<SubtransStore>>` and a `SubxidCache`.

Semantics follow PostgreSQL's `SnapshotData`:

- ids below `xmin` have finished;
- ids at or above `xmax` had not started;
- ids in `[xmin, xmax)` are running exactly when listed in `xip`.

`Snapshot::new`/`assemble` sort `xip` numerically and deduplicate; entries
outside the range are kept but never consulted.
`xid_in_progress` returns false for special ids and ids below `xmin`, true for
ids at or above `xmax`, true when in `xip`, and otherwise resolves through the
subxid cache or SLRU when `suboverflowed`.
`contains` binary-searches the sorted `xip`; `takes_effect_after(cid)` is
`cid >= curcid`; `xid_visible` is `!xid_in_progress`.

`PartialEq` ignores the subtrans store and subxid cache;
`is_shared_with` additionally requires `Arc::ptr_eq` on the store.

`SnapshotBuilder` starts at `xmin = INVALID`, `xmax = FIRST_NORMAL`,
`curcid = FIRST` and compresses after `MAX_SUBXIDS = 64`. Once overflowed,
`add_xip` pushes only the resolved top parent. A hard cap
`MAX_SNAPSHOT_XIP = 1_000_000` applies only when no subtrans store is
available. `from_table` builds a snapshot from a `TransactionTable`
(`snapshot_xmin`, `snapshot_xmax`, `current_command_id`, in-progress xids).

### 3.1 Registry

`SnapshotRegistry` (`rusty_mvcc/src/snapshot_registry.rs`) keeps
`BTreeMap<SnapshotKey, RegistryEntry>` under one `Mutex`. A key is
`(xmin, xmax, xip, curcid, suboverflowed)` as raw `u32`s. `register` increments
a refcount and returns a `SnapshotGuard`; dropping the guard decrements and
removes the entry at zero. `oldest_xmin()` takes the minimum over registered
snapshots, `freeze_horizon(age)` maps it through `FreezeHorizon::from_age`, and
`stats()` reports total, shared and unique counts.

`TransactionManager::oldest_xmin` is the minimum of the local in-progress
horizon and the registry horizon, so a long-running registered snapshot pins
vacuum.

## 4. Commit log (CLOG) and the SLRU

### 4.1 Status encoding

Two bits per xid, four xids per byte (`rusty_mvcc/src/clog.rs`):

| bits | status |
|---|---|
| 0 | `InProgress` |
| 1 | `Committed` |
| 2 | `Aborted` |
| 3 | `SubCommitted` |

### 4.2 Geometry

A stored SLRU page is 8192 bytes with a 4-byte checksum, so the payload is
`SLRU_PAYLOAD_SIZE = 8188`. Therefore:

```
CLOG_XACTS_PER_PAGE     = 8188 * 4 = 32_752
CLOG_PAGES_PER_SEGMENT  = 32
CLOG_XACTS_PER_SEGMENT  = 1_048_064
segment name            = {segment:04X}
```

The CLOG module and crate documentation say “32 768 xids per page” and
“1 048 576 per segment”, which does not match the constants or the
`page_and_segment_math` test (`rusty_mvcc/src/clog.rs`, `rusty_mvcc/src/lib.rs`).
The constants govern the code.

### 4.3 Behaviour

`Clog` wraps `Mutex<SlruBuffer<SlruPage>>`; `in_memory()` and `open(dir)` select
memory or file backing.

- `get_status`: below the truncation floor returns `Committed`; a missing page
  returns `InProgress`; a checksum error also returns `InProgress`.
- `set_status(&mut self)`: below the floor returns `InvalidXid`; otherwise
  pins and writes the two bits.
- Persistence is explicit: `set_status` only touches the buffer.
  `checkpoint` writes all dirty pages and fsyncs each touched segment;
  `flush(lsn)` does the same and records a durable LSN. A failed sync leaves
  pages dirty for retry.
- `truncate(before)` drops cached pages and whole segments below the page of
  `before`. It persists the floor first and refuses while any page is pinned.
- Reads below the floor are deliberately reported as `Committed`, because
  truncation is only legal after freezing.

### 4.4 Generic SLRU

`SlruBuffer<T>` (`rusty_mvcc/src/slru.rs`) keeps an optional directory, open
segment files, an in-memory page map, a fixed slot vector, a page-to-slot
index, a clock hand, a persisted floor, stats, a flushed LSN and an optional
sync hook. Defaults: 32 pages per segment, 4-byte checksum, 8188-byte payload,
16 slots.

```
SlruPage = [ crc32c(payload) : 4 ][ payload : 8188 ]     8192 bytes
segment file name = %04X
Slot { page: Option<u32>, data, pin_count, referenced, dirty }
```

- `pin(page)` checks the floor, serves resident pages as hits, otherwise finds
  a clock victim, writes back if dirty, loads and pins.
- `pin_existing(page)` returns `None` below the floor or when absent.
- Eviction is approximate LRU: sweep at most `capacity * 2` slots, skipping
  pinned ones and clearing `referenced` once; if everything is pinned it
  returns `MvccError::Unsupported`.
- `SlruPin` marks the slot dirty on `DerefMut` and unpins plus sets
  `referenced` on drop.
- `checkpoint` = write dirty slots, fsync touched segments (or hook), mark
  clean.
- `flush(lsn)` is conservative: no page-level LSN tracking, so it flushes every
  dirty page and records the maximum LSN.
- `truncate(keep_page)` is monotonic, persists the floor before deleting, and
  removes only segments entirely below it.

An older eager `Slru` loader (reads whole segments into a `BTreeMap` at open)
remains in the module, documented as retained during migration; no store uses
it.

## 5. Multixact

`MultiXactId(u32)` with `INVALID = 0`; ids start at 1. A
`MultiXactMember { xid, status }` has status `KeyShare=0`, `Share=1`,
`NoKeyUpdate=2`, `ForUpdate=3`, `Update=4`
(`rusty_mvcc/src/multixact.rs`).

Two SLRUs mirror `pg_multixact`, under `dir/members` and `dir/offsets`:

- members: 8-byte slots; a header slot is `mxid (4) + member count (4)`, each
  member slot is `xid (4) + status (1) + zero pad (3)`;
- offsets: 8-byte slots indexed by mxid: `(member slot offset, count)`, where
  count 0 means “not tracked”.

There are 1023 slots per 8188-byte page, so 4 payload bytes are unused per
page. `create` rejects an empty member list, reports `Wrap` at `u32::MAX`,
allocates a contiguous span of `count + 1` member slots and writes header,
members and offset. `TOMBSTONE = u32::MAX - 1` marks truncated groups;
`u32::MAX` is rejected as corrupt.

`open` calls `rebuild`: it scans member headers from the floor until the first
mxid 0, skips tombstones, rejects duplicates and the reserved id, reconstructs
offsets by scanning every offsets page, and requires both SLRUs to agree
exactly. `truncate(before)` tombstones member headers, clears offset entries
and truncates only the **offsets** SLRU; member pages are never reclaimed.
`oldest_multixact` scans offsets and reports the smallest live id or
`next_mxid`. Exhaustion is handled by explicit errors, not 2^31 comparison.

## 6. Subtransactions

`SubtransStore` (`rusty_mvcc/src/subtrans.rs`) is
`Mutex<SlruBuffer<SlruPage>>` with one 4-byte parent slot per xid;
`SUBTRANS_SLOTS_PER_PAGE = 8188 / 4 = 2047`.

- `set_parent` writes little-endian; below the floor is `InvalidXid`.
- `parent` reads a slot, treating 0 as `None`.
- `top_parent` follows links transitively, stopping on a cycle (returning the
  last id); `try_top_parent` reports `Corrupt` on a cycle.
- `SubxidCache` is a bounded `BTreeMap` of capacity 64 with an `overflowed`
  flag; snapshots carry it and fall back to the SLRU on overflow.

## 7. Two-phase commit

`rusty_mvcc/src/twophase.rs` stores prepared transactions in an optional
directory plus `BTreeMap<String, PreparedTransaction>` keyed by GID.

- `PreparedTransaction::new` rejects empty or oversized GIDs
  (`MAX_GID_LEN = 200`) and empty xid lists, sorts and dedups xids, and moves
  the first normal xid to index 0 as the top-level xid.
- One file per transaction: `{top_xid:08X}.twophase`.
- Record: `magic "RPG2PC01" || u32 xid count || xids || u32 gid len || gid ||
  CRC32C`.
- `persist` writes `.tmp`, `sync_all`s, renames and fsyncs the directory.
- `open` loads every `*.twophase` file, rejecting duplicate GIDs
  (`DuplicateGid`) and corrupt records.
- `prepare` rejects a duplicate GID and persists before inserting. `commit`
  and `rollback` are the same removal operation (file plus record plus
  directory fsync); outcome semantics live in the transaction manager.

Manager integration (`rusty_mvcc/src/manager.rs`): `prepare` requires a
top-level transaction with an assigned xid, no active descendants and an active
handle; it persists the record, marks the handle `Prepared`, and removes the
handle from the active set while leaving the xids `InProgress` in CLOG.
Prepared xids are included in `in_progress_xids`, so they appear in `xip` and
pin snapshots until resolved. `commit_prepared`/`rollback_prepared` set CLOG for
every xid, remove the record, resolve descendants when the handle is known, and
record timestamps. On startup, `open_with_xidgen` raises `next_xid` past the
generator's peek and past the largest recovered prepared xid + 1.

## 8. Commit timestamps

`rusty_mvcc/src/commit_ts.rs` stores one 8-byte slot per xid:

```
0     no outcome
1     aborted
n >= 2  committed at (n - 2) microseconds since the Unix epoch
```

(`COMMITTED_BIAS = 2`). There are 1023 slots per 8188-byte page.
`record_commit_now`, `record_commit` and `record_abort` write through the SLRU;
below the floor they return `InvalidXid`, and an unrepresentable timestamp
returns `Wrap`. `last_committed` tracks the newest `(xid, micros)` and rescans
stored pages once after reopen. `truncate` resets that cached marker.

The manager exposes this as `pg_xact_commit_timestamp` and
`pg_last_committed_xact`.

## 9. Tuple header, hint bits and visibility

`HeapTupleHeader` (`rusty_mvcc/src/tuple.rs`) is this project's own Rust
struct, not PostgreSQL's byte layout: `xmin`, `xmax: Xmax::{None, Xid, Multi}`,
`cid`, `infomask` and `hints: Cell<InfoMask>`.

`InfoMask` bits:

```
bit 0  HAS_XMAX        bit 5  IS_SHARED       (multixact has a locker)
bit 1  UPDATED         bit 6  IS_KEYSHARE
bit 2  DELETED         bit 7  XMIN_COMMITTED  (hint)
bit 3  FROZEN          bit 8  XMIN_ABORTED    (hint)
bit 4  IS_MULTI        bit 9  XMAX_COMMITTED  (hint)
                       bit 10 XMAX_ABORTED    (hint)
```

Hint bits live in a `Cell`, not in the persisted `infomask`, and are excluded
from `PartialEq`. They are best-effort, not WAL-logged, and are only trusted
when the snapshot proves the xid already finished.

`Visibility` is `Visible`, `NotVisible` or `InProgress`. The algorithm in
`visibility_inner`:

```
insert side:
  if FROZEN or xmin == FROZEN            -> visible
  else if xmin == current_xid:
       if snapshot.takes_effect_after(cid) -> NotVisible
       else continue
  else if a trustworthy hint exists:
       Committed -> continue
       Aborted   -> NotVisible
       else      -> InProgress
  else if snapshot.xid_in_progress(xmin) -> InProgress
  else read CLOG, set hint, apply the same mapping

delete side (no xmax -> Visible):
  xmax == current_xid:
       takes_effect_after(cid) ? NotVisible : Visible
  trustworthy committed hint -> NotVisible
  any other hint             -> Visible
  in-progress snapshot xmax  -> Visible
  else CLOG: Committed -> NotVisible
             Aborted / InProgress / SubCommitted -> Visible
```

Note the asymmetry: an in-progress inserter yields `InProgress`, while an
in-progress deleter leaves the tuple `Visible`.

Multixact visibility (`visibility_with_multixact`) requires the store:
unresolved or missing members are `InProgress`; if no member is an update and
`IS_UPDATED` is unset the tuple is `Visible`; otherwise the update member
decides (`Committed -> NotVisible`, `Aborted -> Visible`, else `InProgress`).
Without a store, a multixact `xmax` makes `visibility` return `InProgress`.

`mark_updated`/`mark_deleted` set `xmax`, `cid`, the relevant flags and clear
xmax hints; `mark_multixact` records `Xmax::Multi`; `mark_frozen` sets `FROZEN`.

## 10. Visibility map

`rusty_mvcc/src/visibility_map.rs` keeps one bit per heap block. A stored page
is 8192 bytes: a 4-byte CRC32C of the bit array followed by 8188 bitmap bytes,
covering `VM_BITS_PER_PAGE = 65_504` heap blocks.

`is_visible`, `set_visible` and `clear_visible` operate on the bit; `open`
verifies every page checksum and rejects mismatches as `Corrupt`; `checkpoint`
writes dirty pages with checksums and fsyncs; `reload` re-reads; `truncate`
keeps `ceil(blocks / VM_BITS_PER_PAGE)` pages.

Only the all-visible bit exists (no all-frozen bit), and nothing in the crate
consumes the map: outside its module it is only re-exported from `lib.rs`.

## 11. Horizon, freeze, watermark

- `xid_age(xid, now) = now - xid` wrapping, correct only within 2^31
  (`rusty_mvcc/src/vacuum.rs`).
- `FreezeHorizon { oldest_xmin, freeze_limit }`; `from_age` computes
  `oldest_xmin - freeze_min_age` wrapping, raising a reserved result to
  `FIRST_NORMAL`.
- `can_freeze` rejects `INVALID` and `FROZEN` and otherwise requires
  `xid.is_older_than(freeze_limit)`.
- `FreezePlan::compute` returns `None` with no registered snapshot.
  `compute_from` builds a normal and an aggressive horizon, marks
  `aggressive` if any relation's `relfrozenxid` is older than the aggressive
  limit, sets `cutoff_xid` accordingly and selects relations older than the
  cutoff. `RelationFrozenXid` carries `relminmxid`, but `compute_from` never
  reads it.
- `VacuumStats` is counters plus `horizon_advanced`.
- `WatermarkFile` persists one `u32` in a 16-byte file
  (`magic "RPGWM001" || value || CRC32C`), written atomically (temp file,
  fsync, rename, parent fsync). It backs both the SLRU truncation floor and the
  `XidGen` reserved high-water mark.

There is no vacuum executor in this crate: only horizons, plans and counters.

## 12. Error taxonomy

`MvccError` (`rusty_mvcc/src/error.rs`): `InvalidXid(TransactionId)`, `Wrap`,
`Io(io::Error)`, `Corrupt(String)`, `SubXidOverflow`, `DuplicateGid(String)`
(SQLSTATE 42710), `Unsupported(String)`.

`From<StorageError>` maps `Io -> Io`, `Corrupt -> Corrupt`, `InvalidPage ->
Corrupt`, `NoSpace -> Corrupt`, `OutOfBuffers -> Unsupported`,
`Wal`/`Recovery -> Corrupt`.

## 13. Concurrency rules

- Poisoned mutexes are recovered with `PoisonError::into_inner`
  (`rusty_mvcc/src/lib.rs:lock`).
- XID allocation is a CAS loop over `next`/`end` atomics; batch reservation is
  serialized by a mutex over the watermark file.
- `TransactionManager` documents the lock order `inner`, `snapshots`, `clog`,
  `commit_ts`, `subtrans`, `xidgen` (`rusty_mvcc/src/manager.rs`).
  `assign_xid` takes `inner`, then `clog`, then `subtrans`; `commit`/`abort`
  take `inner`, then `clog`, then `commit_ts`.
- Every SLRU-backed store holds one mutex around its `SlruBuffer`; a pin holds
  a `&mut` borrow, so pins are exclusive within a store. There are no latches
  or condition variables.
- CLOG and subtransaction files assume a single writer process.

## 14. Security properties

- XIDs and statuses are fixed-width; no length is taken from untrusted data.
- SLRU pages are checksummed on read; a bad checksum is rejected (`open`) or
  treated as `InProgress` (`Clog::get_status`), never interpreted as data.
- Two-phase records carry magic, length bounds and CRC; file names are matched
  to their embedded xid.
- Watermark files and the visibility map carry magic/version/CRC.
- Prepared GIDs are bounded to 200 bytes.
- Hint bits are an optimization and cannot make an in-progress transaction visible, because they are only trusted when the snapshot proves the xid finished.

## 15. Complexity notes

| operation | cost |
|---|---|
| `is_older_than` | O(1) |
| `xip` membership | O(log n) after sort |
| `SnapshotBuilder::add_xip` | O(1) amortized, subxid compression at 64 |
| CLOG status read/write | O(1) + SLRU pin |
| SLRU eviction | bounded `capacity * 2` sweep |
| CLOG checkpoint | O(dirty pages + touched segments) |
| multixact `create` | O(members) |
| multixact rebuild | O(stored member/offset pages) |
| `top_parent` | O(depth) |
| visibility | O(1) with hints, else CLOG lookup |
| `TransactionId::offset` | O(distance) |
| registry `oldest_xmin` | O(registered snapshots) |

## 16. Known gaps

- **`Xid64`/`Xid64Gen` have no consumer**; only re-exported
  (`rusty_mvcc/src/lib.rs`, `rusty_mvcc/src/xid64.rs`).
- **The old eager `Slru` loader is unused** and retained during migration
  (`rusty_mvcc/src/slru.rs:Slru`).
- **`SlruBuffer::flush` flushes every dirty page**; there is no page-level LSN
  tracking (`rusty_mvcc/src/slru.rs`).
- **CLOG capacity docs disagree with the code**: 32,768/1,048,576 claimed vs
  32,752/1,048,064 from the constants (`rusty_mvcc/src/clog.rs`).
- **CLOG checksum failures are swallowed as `InProgress`** by `get_status`
  (`rusty_mvcc/src/clog.rs:Clog::get_status`).
- **`Clog::truncate` refuses while any SLRU page is pinned**
  (`rusty_mvcc/src/clog.rs`, `rusty_mvcc/src/slru.rs`).
- **Multixact truncation never reclaims member space**; only offsets are
  truncated and member headers become tombstones
  (`rusty_mvcc/src/multixact.rs:MultiXactStore::truncate`).
- **Multixact ids do not use wraparound comparison**; exhaustion is an error,
  `create` fails at `u32::MAX`, and `rebuild` rejects it
  (`rusty_mvcc/src/multixact.rs`).
- **Multixact rebuild assumes a contiguous member stream** and stops at the
  first zero header (`rusty_mvcc/src/multixact.rs:MultiXactInner::rebuild`).
- **`SnapshotRegistry` keys ignore the subtrans store**, while
  `is_shared_with` compares it by pointer
  (`rusty_mvcc/src/snapshot_registry.rs`, `rusty_mvcc/src/snapshot.rs`).
- **`TransactionManager::build_snapshot` silently falls back to an empty
  `xip`** when `try_build_snapshot` fails (`rusty_mvcc/src/manager.rs`).
- **`open_with_xidgen` raises only `next_xid`, not the `XidGen` counter**,
  while `assign_xid` draws from `xidgen` (`rusty_mvcc/src/manager.rs`).
- **Recovered prepared transactions lose their in-memory handle**, so
  `finish_prepared` updates CLOG and timestamps but not transaction state or
  descendants (`rusty_mvcc/src/manager.rs`).
- **Two-phase file names are keyed by top-level xid with no cross-GID
  collision check**; store-level `commit` and `rollback` are the same removal
  with no outcome semantics (`rusty_mvcc/src/twophase.rs`).
- **`CommitTimestampStore::len` rescans all stored pages** on every call
  (`rusty_mvcc/src/commit_ts.rs`).
- **Hint bits are in-memory only**, never persisted or WAL-logged and excluded
  from header equality (`rusty_mvcc/src/tuple.rs`).
- **The visibility map has only all-visible, no all-frozen, and no consumer**
  (`rusty_mvcc/src/visibility_map.rs`).
- **`FreezePlan::compute_from` ignores `relminmxid`**
  (`rusty_mvcc/src/vacuum.rs`).
- **There is no vacuum executor**: no heap scan, dead-tuple removal or freeze
  application (`rusty_mvcc/src/vacuum.rs`).
- **`XidGen::reserve` wraps silently** from `u32::MAX` to `FIRST_NORMAL`
  (`rusty_mvcc/src/xidgen.rs`).
