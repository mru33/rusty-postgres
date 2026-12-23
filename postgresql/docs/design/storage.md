# Storage: pages, relation files, buffer pool, heap

This chapter documents the storage foundation (`rusty_storage`) and the row-store
heap access method (`rusty_heap`) as they exist in the code. It covers the 8 KiB
slotted page, checksums, relation-file segments, direct and mapped I/O, the
sharded buffer pool and its latches, the free-space and visibility forks, the
tuple and TOAST encodings, and the heap's WAL-backed DML and vacuum paths.

Everything here is safe Rust: `rusty_storage/src/lib.rs` and
`rusty_heap/src/lib.rs` both declare `#![forbid(unsafe_code)]` and
`#![deny(missing_docs)]`. Descriptors, `fsync`, `fadvise`, `mmap` and NUMA calls
go through `rusty_sys`.

## 1. Crate map

```
rusty_storage
  page.rs      slotted 8 KiB page, ItemId, PageCodec
  checksum.rs  CRC32C, page checksum
  smgr.rs      RelationFile, 1 GiB segments, direct I/O, mmap
  async_io.rs  io_uring with synchronous fallback
  latch.rs     atomic reader/writer latch
  buffer.rs    sharded buffer pool, WAL ordering, checkpoint
  wal.rs       WalSink / WalWriterHandle, full-page-image codec
  fork.rs      simple .fsm and .vm forks
  failpoint.rs crash-injection hooks
  bench.rs     buffer-pool micro-benchmarks

rusty_heap
  page.rs   line-pointer helpers, redirect/history chains, pruning
  tuple.rs  tuple encoding, toast descriptors
  toast.rs  chunked out-of-line values, toast index
  fsm.rs    category free-space map over a .fsm fork
  vm.rs     all-visible map over a .vm fork
  store.rs  PageStore: buffer pool + per-block content latches + page compression
  heap.rs   HeapTable: insert/update/delete/scan/vacuum/analyze/statistics
  wal.rs    heap WAL records and redo
```

## 2. The 8 KiB page

`rusty_storage/src/page.rs` defines `PAGE_SIZE = 8192` and a 24-byte header.
Header fields are little-endian, which the module documents as a deliberate
choice so golden page bytes are host-independent
(`rusty_storage/src/page.rs:Page::init`).

```
 offset size field
 ------ ---- -------------------------------------------------
 0      8    pd_lsn              last WAL record that touched the page
 8      2    pd_checksum         CRC32C folded to 16 bits
 10     2    pd_flags            heap uses bit 0 = PD_ALL_VISIBLE
 12     2    pd_lower            end of the line-pointer array
 14     2    pd_upper            start of the item payload area
 16     2    pd_special          start of the special area
 18     2    pd_pagesize_version 0x2004 = 8192 | layout version 4
 20     4    pd_prune_xid        pruning hint
 ------ ---- -------------------------------------------------
 24          line pointers grow upward: 4 bytes each
             ... free gap (pd_lower .. pd_upper) ...
             item payloads grow downward from pd_special
 special     access-method private area (heap keeps none)
```

### 2.1 Line pointers

An `ItemId` is a packed `u32` (`rusty_storage/src/page.rs:ItemId::encode`):

```
 bits 0..15   payload offset (max 0x7FFF)
 bits 15..17  flags: LP_UNUSED=0, LP_NORMAL=1, LP_REDIRECT=2, LP_DEAD=3
 bits 17..32  payload length (max 0x7FFF)
```

`ItemId::encode` rejects offset or length above 32767 and flags above 3 with
`StorageError::Corrupt`. `LP_REDIRECT` carries a target byte offset in its
offset field instead of a payload offset; `rusty_heap` reuses the length field
to record a preserved history line pointer (see §8.1).

### 2.2 Invariants and validation

`Page::validate` enforces:

- `24 <= pd_lower <= 8192`, `24 <= pd_upper <= 8192`, `pd_special <= 8192`;
- `pd_lower <= pd_upper <= pd_special`;
- `(pd_lower - 24) % 4 == 0` (line-pointer area is whole entries).

A malformed header is `StorageError::InvalidPage`; a misaligned line-pointer
area is `StorageError::Corrupt(String)`. `Page::item_count` returns `0` for a
malformed `pd_lower` rather than panicking, and `Page::get_item` re-checks that
the referenced range lies within `pd_upper..pd_special` and inside the page.
The storage layer never panics on malformed on-disk input; this is stated in
`rusty_storage/src/error.rs`.

### 2.3 Algorithms

- `Page::insert_item`: payloads are aligned up to 8 bytes (`MAXALIGN`). It
  requires `ITEM_ID_SIZE + aligned <= free_space`, moves `pd_upper` down by the
  aligned length and refuses if the new upper would overlap the next line
  pointer. Payload padding bytes are zeroed. Returns the line-pointer index.
- `Page::delete_item`: marks the line pointer `LP_UNUSED`; the payload hole is
  not reclaimed until compaction.
- `Page::defragment`: collects live entries in index order, resets the page,
  and re-inserts them. This **renumbers** line pointers, so `rusty_heap` uses a
  different routine when redirects must survive (§8.1).
- `Page::free_space`: `pd_upper - pd_lower`, saturating.
- `MAX_ITEM_SIZE` is `(8192 - 24 - 4) & !7 = 8160` bytes.

Complexity: insert/get/delete are O(1); `defragment` is O(items) with
allocation per live item.

## 3. Checksums

`rusty_storage/src/checksum.rs` implements CRC32C in software with a
compile-time generated 256-entry table (reflected Castagnoli polynomial
`0x82F63B78`). `crc32c` uses the standard init `0xFFFF_FFFF` and final
inversion; the documented test vector `"123456789" -> 0xE3069283` is asserted
in the unit tests.

`page_checksum` computes the CRC of the whole page while virtually zeroing the
two checksum bytes at offset 8 (without mutating the caller's buffer), so the
value is idempotent. `page_checksum16` folds the 32-bit CRC with
`crc ^ (crc >> 16)`. `verify_page_checksum` reads the stored little-endian value
and compares; inputs shorter than 10 bytes fail rather than panic.

Checksum policy is per buffer pool (`Checksums::On` / `Checksums::Off`,
default `Off` in `rusty_storage/src/buffer.rs`) and per heap
(`HeapTable::set_checksums`, default false in `rusty_heap/src/heap.rs`).

## 4. Relation files and segments

`rusty_storage/src/smgr.rs` stores a relation as a chain of segment files.

```
 block 0 .. 131071          <base>          segment 0  (up to 1 GiB)
 block 131072 .. 262143     <base>.1        segment 1
 block 131072*k ..          <base>.k        segment k
```

`RELSEG_SIZE = 128 * 1024` blocks and `RELSEG_SIZE_BYTES = 1 GiB`
(`rusty_storage/src/smgr.rs:RELSEG_SIZE`). `segment_number` and
`block_in_segment` are the arithmetic; `segment_path` appends `.{n}` for
`n > 0`.

`RelationFile` keeps a `BTreeMap<u32, File>` of lazily opened segments:

- `create` truncates segment 0 and `fsync`s the parent directory before returning.
- `open` probes segments `0, 1, 2, ...` until the first `NotFound`; a sparse hole
  therefore ends discovery. It fails if no segment exists.
- `read_block`/`write_block` map a block to `(segment, offset)`, create the
  segment on demand, preallocate with `ftruncate` when writing past EOF, and
  apply the configured `CacheAdvice` (`posix_fadvise`) to the target range.
- `nblocks` returns the highest occupied block across segments; a sparse hole
  below the last segment is counted in the address space.
- `extend_to`/`extend` `ftruncate` each affected segment to the exact length.
- `fsync`/`fdatasync` iterate every open segment; `fdatasync` reaches
  `Disk::datasync`, which file-backed disks implement with the real
  `fdatasync`, while other disks fall back to a full sync. `Drop` closes
  descriptors by clearing the map.

### 4.1 Direct I/O

`DataFileMode::Direct` opens files with `O_DIRECT = 0o40000`. If the filesystem
rejects the flag or a direct read/write, the relation permanently falls back to
buffered I/O (`RelationFile::direct_fallback`). Alignment rules
(`rusty_storage/src/smgr.rs:validate_direct_io`):

```
 offset  multiple of 512
 length  positive multiple of 512
 buffer  address multiple of 4096
```

`AlignedBuffer` obtains page-aligned memory by mapping `/dev/zero` through
`rusty_sys::Mmap` rather than allocating a temporary file.

### 4.2 Mapped relations

`MappedRelation` maps each segment read-only on first access and returns a
zero-copy `&[u8]` for a block. Segment length is re-read on every access, and a
short mapping is replaced when a writer grows the file. If mapping fails or the
block is outside the mapped range, it falls back to `RelationFile::read_block`
into an internal page. `invalidate` drops all mappings. Concurrency contract
from the module docs: several readers (one value per thread) may read while a
single writer appends through `RelationFile`; a value is not shared across
threads.

### 4.3 Asynchronous I/O

`rusty_storage/src/async_io.rs` wraps `rusty_sys::IoUring`. `AsyncIo::new`
silently falls back to blocking `pread`/`pwrite` when the ring cannot be created
(zero entries, old kernel, seccomp). Any submission error disables the ring for
the rest of the engine's life and is recorded in `fallback_reason`. Batch
helpers (`write_batch`, `read_batch`, `write_batch_and_fsync`) loop submissions;
they do not pipeline multiple outstanding operations at this layer.

## 5. Latches

`rusty_storage/src/latch.rs` implements `Latch<T>` over one `AtomicU32` plus a
`std::sync::RwLock<T>`:

```
 bit 31      exclusive holder
 bits 16-30  writers waiting
 bits 0-15   shared holders
```

Properties:

- Writer-preferring: a writer increments the waiting count before spinning,
  and new readers back off while any writer waits. It is not FIFO.
- Contention is resolved by `std::thread::yield_now` spinning, not parking.
- Not reentrant and no in-place upgrade; `try_write` is the only way to probe
  for exclusive access while holding a read guard.
- The protected value lives in an `RwLock`, so guards hand out references
  without `unsafe` interior mutability.

## 6. The buffer pool

`rusty_storage/src/buffer.rs` implements `BufferPool`.

```
BufferTag { rel: u32, block: u32 }
BufferId  { shard: usize, slot: usize }

BufferPool
  shards: Vec<Shard>            count = capacity.next_power_of_two()
  shard_mask
  wal: Option<WalWriterHandle>
  failpoint / last_checkpoint / checksums / codec / prefetch_* latches

Shard (repr(align(64)))
  Latch<ShardInner>
    slots: Vec<BufferSlot>     page, compressed, usage, pin_count, dirty, lsn, version
    index: HashMap<BufferTag, usize>
    clock_hand
    writeback: VecDeque<WritebackEntry>
    stats: BufferStats { hits, misses, evictions, writes }
```

### 6.1 Sharding

A tag's shard is `hash(tag.rel) & shard_mask` using a 64-bit multiply/xor
finalizer (`BufferPool::shard_for`). Every page of one relation therefore lands
in the same shard, and different relations spread across shards. Capacity is
divided evenly, each shard gets at least one slot (small pools keep `capacity`
per shard). Cross-shard operations (flush, checkpoint, stats) visit shards one
at a time and never hold two shard latches.

### 6.2 Clock sweep

`ShardInner::evict_one` scans at most `capacity * (USAGE_MAX + 2)` slots:

```
loop over clock_hand:
  if pin_count > 0      -> skip
  if usage_count > 0    -> usage_count -= 1, skip   (second chance)
  else                  -> evict
```

`USAGE_MAX = 5`. A successful access sets `usage_count = USAGE_MAX`. On
eviction a dirty page is moved to the shard's write-back queue instead of being
dropped, and `evictions` is incremented. If every slot is pinned the caller
retries until a 10-second deadline (`BUFFER_WAIT_TIMEOUT`), then returns
`StorageError::OutOfBuffers`.

### 6.3 Read / write / pin

`BufferPool::read(tag, loader)`:

1. Look up the tag under the shard latch; on a hit verify the checksum (if
   enabled), refresh usage, increment the pin count and return.
2. Otherwise count a miss, release the latch and run `loader` **without** the
   shard latch (the loader must not re-enter the pool).
3. Verify the loaded page, optionally compress it through the `PageCodec`.
4. Re-check the cache (another thread may have inserted the same tag), then
   loop evicting a victim until one is found or the deadline expires.

`BufferPool::write(tag, page)` stores the page, marks it dirty, pins it and
returns its id. `register_dirty(tag, lsn)` is the normal path for a logged
change: it marks the buffer dirty, records the WAL end LSN and raises
`page.lsn` to at least that LSN. `pin`/`unpin` adjust the pin count;
`page(id)` returns a decompressed, checksum-verified copy; `with_page` runs a
closure on the raw page while the shard latch is held.

### 6.4 Write-ahead rule

`prepare_wal` runs before every data-page write:

```
if WAL installed:
    if slot.lsn == 0:  append a full-page image, set lsn and page.lsn
    flush_upto(lsn)                     -> data page cannot precede its log
    failpoint AfterWalFlush
failpoint DuringDataWrite
writer(tag, page)
```

A dirty slot is never written without this step. If the write fails the slot
stays dirty (or stays queued), so a later flush retries it; a version counter
prevents an old in-flight write from clearing a newer dirty state
(`BufferPool::flush_shard`).

### 6.5 Flush and checkpoint

`flush` writes queued pages before resident dirty pages, because the queue holds
older evicted versions of a tag and order must be preserved. `checkpoint`
records `redo_lsn = wal_durable_lsn()` **before** flushing, writes every dirty
page, hits the optional `DuringFsync` failpoint, then records
`Checkpoint { redo_lsn, end_lsn, flushed }`. There is no background writer
thread inside the pool: flushing is caller-driven.

### 6.6 Prefetch

With a `PrefetchPolicy` of `WillNeed` (lookahead 1) or `Sequential` (2), each
read records the following block tags in a bounded queue (4096 entries).
`read_ahead`/`read_ahead_async` drain the queue, load missing pages, unpin them
and update `PrefetchStats { hits, misses, loaded }`. Recording and loading are
separate so one call performs a bounded amount of work.

### 6.7 Compression, checksums, memory advice

- `PageCodec` is an optional pair of function pointers; pages are kept
  compressed in the slot and decompressed by `page()`. Default is no codec.
- `Checksums::On` verifies on read and refreshes on write; default `Off`.
- `BufferPoolConfig { huge_pages, prefault }` is applied through
  `madvise` when the pool memory is an mmap region; outcomes are reported as
  `MemoryAdviceOutcome::{NotRequested, Applied, Unsupported, Failed}`.
- `NumaConfig` optionally pins the allocating thread and sets a memory policy
  per shard (`NumaOutcome::{Local, Applied, Unavailable}`); failures never
  prevent allocation.

## 7. Free-space and visibility forks

There are two independent implementations of the FSM/VM idea.

### 7.1 Simple forks in `rusty_storage::fork`

Header (24 bytes): magic `0x5250464B`, version 1, kind (1 FSM, 2 VM), reserved,
block count, payload length, CRC32C of header-with-checksum-zeroed plus
payload, reserved. A damaged or truncated fork is rejected on open.

- `FreeSpaceMap`: one `u16` per block (saturating at 65535); `find_page` is a
  linear first fit.
- `VisibilityMap`: two bits per block, `2n` all-visible and `2n+1` all-frozen;
  `MAX_FORK_BLOCKS = 0x00FF_FFFF` bounds allocation.

### 7.2 Heap forks in `rusty_heap`

`rusty_heap/src/fsm.rs` uses a page-structured map: each fork page is an
8-byte header (`RFSM`, version 1) plus 4092 `u16` entries; block `b` lives in
page `b / 4092`, slot `b % 4092`. Lookups go through in-memory free-space
categories `2^c` (max category 15), so `find_page` starts at the smallest
category that can satisfy the request instead of scanning every block.

`rusty_heap/src/vm.rs` persists one all-visible bit per block in a `*.vm` fork
page with a 16-byte header (`RVVM`, version, CRC32C, reserved) covering 65408
heap blocks per page. `VisibilitySnapshot` is an immutable clone of the bits.

The 24-byte-header VM in `rusty_storage` and the 16-byte-header VM in
`rusty_heap` are separate formats; they are not interchangeable.

## 8. Heap: pages, tuples, TOAST

### 8.1 Line pointers, redirects and history

`rusty_heap/src/page.rs` interprets line pointers as tuple slots. A
`LP_REDIRECT` stub stores the target's byte offset in its offset field and,
unlike PostgreSQL, stores `history + 1` in its length field when it preserves
an older version (`set_redirect`). `redirect_chain` follows stubs, collecting
history entries and detecting loops; `redirect_history` reads one entry.

```
line pointer 0  REDIRECT ---> line pointer 3 (newest)
                  length-1 -> 2 (preserved older version)
line pointer 2  HISTORIC tuple, ctid -> 3
line pointer 3  NEWEST tuple, ctid = INVALID
```

`prune_page` marks callback-dead tuples, drops dead pointers and redirects whose
target is gone, and compacts only when no redirect survives. When redirects must
survive, `compact_page_preserving_indexes` rebuilds the page keeping every line
pointer index stable.

### 8.2 Tuple encoding

`rusty_heap/src/tuple.rs` defines the format:

```
 0    2  magic 0x5254 ("RT")
 2    1  version 1
 3    1  flags (must be 0)
 4    4  total length
 8    4  xmin
 12   4  xmax
 16   4  cid
 20   1  info mask (HAS_XMAX | UPDATED | DELETED | FROZEN)
 21   2  attribute count
 23   4  ctid block
 27   2  ctid offset
 29      null bitmap ((count+7)/8)
 ...     per attribute: type OID (4) + length field (4)
 ...     values, each padded to 8-byte alignment
```

Limits: `MAX_ATTRIBUTES = 1600`, `MAX_TUPLE_SIZE = 1 MiB`,
`TUPLE_HEADER_SIZE = 29`. The length field uses the top bits as flags:

```
 bit 31  EXTERNAL: value lives in TOAST; payload is a 16-byte pointer
 bit 30  COMPRESSED: inline LZ4 payload
 low 30  payload length (LENGTH_MASK)
```

An external pointer is `toast_id (8) | total_len (4) | codec tag (1) | pad`
(`EXTERNAL_POINTER_SIZE = 16`). `encode_tuple` rejects datums the codec cannot
represent (for example arrays, returning `UnsupportedType`), and `decode_tuple`
validates magic, version, flags, total length, attribute count, null bitmap and
descriptors. Hint bits are memory-only: `overwrite_header` writes
`infomask & !hints`.

### 8.3 TOAST

`rusty_heap/src/toast.rs` splits large values into 4 KiB chunks. Each chunk has
a 28-byte header: magic `RTOA`, value id (8), sequence (4), next block (4), next
line pointer (2), flags (2), data length (4). Chunks are indexed by a
`*.toast.idx` relation of 22-byte entries
`(magic 0x5849, reserved, value id, sequence, block, offset)`, so reads use the
index and use chain pointers only for validation and legacy values.
Compression is per column (`Compression::{None, Lz4}`), applied before chunking
with the codec tag kept in the tuple descriptor. `ToastRelation::vacuum` removes
values not in the live set, compacts pages and rewrites the index.

TOAST storage is written through its own `PageStore` and is **not** directly
WAL-logged by `rusty_heap` (the `ToastRelation` holds no `WalWriter`); only the
heap record with the external pointer is logged. Orphan chunks are reclaimed by
vacuum.

### 8.4 PageStore and page compression

`rusty_heap/src/store.rs:PageStore` wraps a `Mutex<RelationFile>` and a
`BufferPool` of `DEFAULT_BUFFERS = 1024` buffers, plus a `HashMap` of per-block
`Arc<Mutex<()>>` content latches, an append latch and a compression setting.
Lock order is documented: page content latch, then buffer pin, then relation
file; FSM/VM/TOAST/WAL mutexes are leaves.

Optional whole-page compression uses a 16-byte header: magic `RCHP`, codec tag,
uncompressed length, CRC32C of the uncompressed page, compressed length. A page
is stored compressed only when it is smaller; reads verify the CRC and fall
back to a raw page when the magic is absent.

## 9. Heap operations

`HeapTable` (`rusty_heap/src/heap.rs`) holds the main `PageStore`, mutexes for
FSM, VM, TOAST, WAL and index callbacks, atomics for block count, toast
threshold, checksums and fillfactor.

### 9.1 Insert

`insert` encodes the tuple (externalising values above the threshold), then
`insert_encoded`:

1. `needed = encoded.len() + 4 + fillfactor_reserve`.
2. Up to `INSERT_ATTEMPTS = 1024` times, `find_or_extend` consults the FSM
   (validating stale entries by reading the page), otherwise appends a page.
3. `PageStore::modify` takes the block latch, inserts the item, clears the
   page's all-visible flag, appends a `HeapRecord::insert`, sets the page LSN,
   appends a full page image, updates the FSM, and clears the VM bit if needed.
4. On `StorageError::NoSpace` the FSM entry is refreshed and the loop retries.

### 9.2 Update and HOT

`update` first tries a HOT update inside the old block: if both the history
copy and the new version fit with fillfactor reserve, it inserts the old bytes
as a history tuple, inserts the new tuple, marks the history header updated and
points its ctid at the new version, repairs the forward link of the previous
newest version, and turns the old line pointer into a redirect with history.
The update is logged as `HeapRecord::update_hot`. If it does not fit, the old
tuple is marked updated (logged as `mark_updated`) and the new version is
inserted elsewhere.

### 9.3 Delete

`delete` marks `xmax`/`cid` if the tuple has no `xmax` yet (a repeated delete is
a no-op), logs `mark_deleted` plus a page image, clears the all-visible flag
and VM bit, and notifies index maintenance.

### 9.4 Scan

`scan_with` walks every block. Per page it collects redirect metadata and
"hidden" versions (versions reachable only through a redirect's history), then
for each line pointer:

- `LP_DEAD` and history/target/hidden entries are skipped;
- `LP_REDIRECT` follows the chain, builds the version chain through `ctid`
  links, and returns the newest version visible to the snapshot (falling back
  to an older preserved version);
- otherwise the tuple is decoded and checked with
  `HeapTupleHeader::visibility(snapshot, clog, current_xid)`.

The filter runs on the full tuple, then projection is applied. `fetch_visible`
is the index-scan path; `index_only_fetch` trusts the VM and page flag when
both mark the block all-visible.

### 9.5 Vacuum

For each block under `modify_main`:

- a tuple is dead when its `xmin` aborted, or when its `xmax` committed and is
  older than `horizon.oldest_xmin()`; dead items become `LP_DEAD`;
- live tuples with `horizon.can_freeze(xmin)` are frozen and counted;
- redirect chains are collapsed and dead history entries forgotten;
- `prune_page` reclaims dead pointers; pages with surviving redirects are
  compacted preserving indexes;
- a page is marked all-visible when nothing was removed and no redirect
  remains, and the VM bit is set or cleared accordingly.

Afterwards TOAST is vacuumed against the live value ids and the VM is flushed.
`VacuumStats::horizon_advanced` is set to `false` unconditionally
(`rusty_heap/src/heap.rs:HeapTable::vacuum`): the heap does not advance the
global horizon itself.

### 9.6 Analyze and space statistics

`analyze` scans visible rows and computes per column: null fraction, min/max
(through `compare_datums`, which supports a subset of `Datum` variants), and a
most-common-value list (up to 256 candidates, top `MCV_LIMIT = 5`).

`table_stats`/`table_stats_fast` produce `pgstattuple`-style counters with a
full per-tuple visibility check or a fast path that trusts the VM plus page flag
and the FSM. `page_stats` asserts the byte accounting identity
`header + item ids + live + dead + free == PAGE_SIZE` for valid pages.
`relation_sizes` measures the main, FSM, VM, TOAST and TOAST-index files;
`space_report` renders a text report; `heap_page_compression_ratio` compares
stored bytes with `blocks * 8192`.

## 10. Heap WAL and redo

`rusty_heap/src/wal.rs` defines `HEAP_RMID = 2`, payload magic `0x4857`,
version 1, a 34-byte header and kinds `Insert=1`, `MarkUpdated=2`,
`MarkDeleted=3`, `UpdateHot=4`. The header carries block/offset, new
block/offset, history offset (`u16::MAX` for none), xid, xmax, cid and tuple
length. `HeapRedo` implements `rusty_wal::ResourceManager` and calls
`HeapTable::apply_redo`.

Redo is idempotent by page LSN: `apply_redo` skips a page whose LSN is at or
past the record LSN. Otherwise it re-applies the record and checks exact
placement: an insert must land on the recorded line pointer, a HOT record's
history and new tuples must land at the recorded indexes, or redo fails with
`HeapError::Corrupt`. Inserts also tolerate finding the identical tuple already
present.

## 11. Concurrency rules

```
lock order: page content latch -> buffer pin -> relation file
leaf mutexes (never held while waiting for a page latch):
  FSM, visibility map, TOAST, WAL, index-maintenance callbacks
no latch is held across a caller filter callback
```

- `HeapTable` methods take `&self` and are safe to share as `Arc<HeapTable>`.
- `PageStore::modify` serialises read-modify-write cycles per block.
- The buffer pool's shard latch protects slot metadata; pin counts are atomics.
- A latch is never reentrant; guards are dropped before reacquisition.
- `MappedRelation` readers run concurrently with one `RelationFile` writer.
- `ToastRelation` is behind a heap mutex, so TOAST access is serialised per
  table.

## 12. Security properties

- `rusty_storage` and `rusty_heap` are `#![forbid(unsafe_code)]`; the unsafe
  boundary is `rusty_sys`.
- Every decode path is bounds-checked and returns an error rather than
  panicking on truncated or hostile bytes: page headers, item ranges, fork
  headers, compressed-page headers, tuple descriptors, toast chunks and index
  entries.
- Forks, compressed pages and TOAST indexes carry magic, version and CRC
  fields; the tuple and WAL records carry magic and version.
- Direct I/O alignment is validated before submitting a read or write.
- `open_path` is called with mode `0o600` for relation segments.

## 13. Complexity notes

| operation | cost |
|---|---|
| page insert/get/delete | O(1) |
| page defragment | O(items) |
| CRC32C | O(bytes), table-driven |
| segment lookup | O(log segments) |
| `RelationFile::open` | O(segments) probing |
| `nblocks` | O(segments) |
| FSM find (simple fork) | O(blocks) |
| FSM find (heap fork) | O(categories + blocks in level) |
| VM bit access | O(1) |
| buffer read hit | O(1) + shard latch |
| clock sweep | bounded by `slots * (USAGE_MAX+2)` |
| heap scan | O(blocks × items) |
| heap vacuum | O(blocks × items), compaction per page |
| analyze | full visible scan |
| toast fetch | O(chunks), index lookups |

## 14. Known gaps

- **Buffer pool has no background writer or WAL writer thread.** Flushing and
  checkpoints are caller-driven (`rusty_storage/src/buffer.rs:BufferPool::flush`,
  `BufferPool::checkpoint`).
- **Checksums are off by default** in the buffer pool and the heap
  (`Checksums::Off` in `buffer.rs`; `HeapTable::checksums` false in `heap.rs`).
- **The latch spins with `yield_now`** and has no parking/queueing
  (`rusty_storage/src/latch.rs`), so heavy contention burns CPU; it is also
  non-reentrant with no upgrade.
- **The buffer pool hands out copies.** `BufferPool::page` clones the page
  (after decompression); there is no zero-copy shared page view, so callers pay
  a copy per access.
- **Sharding is by relation id only**, so all pages of one relation contend on
  one shard latch.
- **`RelationFile::open` stops at the first missing segment**, so it cannot
  discover segments after a hole.
- **`MappedRelation` is read-only and per-thread**; it is not shared and cannot
  write.
- **Async I/O is not pipelined** at this layer: batch helpers await each
  submission in turn (`rusty_storage/src/async_io.rs`).
- **Heap vacuum does not advance the freeze horizon**:
  `stats.horizon_advanced = false` is hard-coded in `HeapTable::vacuum`.
- **Heap `analyze` is a full scan** and MCV tracking is capped at 256
  candidates; min/max only work for the `Datum` variants in `compare_datums`.
- **Heap WAL logs a full page image after every change**
  (`HeapTable::log_page_image`), not a delta; this is expensive per DML.
- **TOAST is not WAL-logged** by the heap; only heap records are. Crash
  recovery can leave orphan toast chunks, reclaimed later by vacuum.
- **Hint bits are never persisted**; visibility is recomputed from the CLOG
  (`overwrite_header` masks them out).
- **The heap owns no index**: index maintenance is a callback trait
  (`IndexMaintenance`) supplied by the server; `NoIndexMaintenance` is the
  default.
- **Two incompatible FSM/VM formats exist** (storage fork vs heap fork), and
  the heap VM has only the all-visible bit, not all-frozen
  (`rusty_heap/src/vm.rs`).
- **Heap page compression is per page and optional**, default `None`
  (`PageCompression::None`).
