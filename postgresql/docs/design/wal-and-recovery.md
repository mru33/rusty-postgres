# WAL and recovery

This chapter documents `rusty_wal` as implemented: the log record format, the
resource-manager tags, compression, full-page images, segment naming and
lifecycle, control files, the writer and group-commit paths, two-phase commit,
commit timestamps, checkpointing, redo dispatch, tail classification and crash
recovery, plus archival, summarization and retention.

`rusty_wal` is a self-contained library. It provides records, segment files,
redo dispatch, archival and summarization, but no server, no transaction
manager and no buffer manager. `rusty_wal/src/lib.rs` maps the modules;
`rusty_storage/src/wal.rs` defines the `WalSink` trait the buffer pool uses to
enforce the write-ahead rule.

## 1. LSN arithmetic

`Lsn(u64)` (`rusty_wal/src/lsn.rs:Lsn`) is a byte offset into the WAL stream.
It offers `new`, `from_u64`, `as_u64`, `segment_number(size)`,
`offset_in_segment(size)`, `segment_start(size)`, `checked_distance`,
`checked_add` and `align_up`. `Display` prints PostgreSQL's
`HIGH/LOW` uppercase hex form.

`align_up` rounds up, treats an alignment of zero as a no-op and saturates at
`u64::MAX`; outside its tests it is not used, so records are not aligned in
production. The `Add`/`Sub` operators are unchecked; segment math divides by
the caller's segment size and requires it to be non-zero.

## 2. Record format

`rusty_wal/src/record.rs` defines a fixed 22-byte header:

```
 offset size field
 0      4    total stored length, LE; bit 31 = compressed
 4      8    previous record LSN
 12     4    transaction id
 16     1    resource-manager id (rmid)
 17     1    info tag
 18     4    CRC32C of the stored record with this field zeroed
 22          payload (uncompressed)
 22     4    uncompressed payload length (compressed records only)
 26          compressed payload
```

`HEADER_SIZE = 22`, `MAX_RECORD_SIZE = 16 MiB`, `MAX_UNCOMPRESSED_PAYLOAD =
MAX_RECORD_SIZE - HEADER_SIZE` and `MIN_COMPRESSION_SAVING = 32`
(`rusty_wal/src/record.rs:MAX_RECORD_SIZE`).

The serialized header is parsed into `RecordHeader` (length, compression flag,
prev, xid, rmid, info, CRC) while `WalRecord` stays the in-memory record used by
redo and the index; the payload is opaque to the header parser
(`rusty_wal/src/record.rs:RecordHeader`).

The record layout itself has no magic or version field, and records may span
segments (`rusty_wal/src/writer.rs:WalWriter::write_bytes`). Versioning lives in
the WAL directory marker (§6.1), so an old log without a marker still scans as
legacy version 1 while a future version fails closed. `WalRecord::peek_len`
rejects a zero length, a length below the header size and a length above the
16 MiB cap, bounding allocation from a corrupt length field.

The `prev` link is written and decoded but not validated for continuity by the
reader, replay or recovery.

## 3. Resource managers and payloads

There is no record-type enum: `rmid` and `info` are raw bytes. The defined
resource managers are:

| rmid | constant | source |
|---|---|---|
| 1 | `PAGE_IMAGE_RMID` | `rusty_wal/src/redo.rs` |
| 2 | `HEAP_RMID` | `rusty_wal/src/wal_records.rs` |
| 3 | `XACT_RMID` | `rusty_wal/src/two_phase.rs` |
| 4 | `FPI_RMID` | `rusty_wal/src/fpi.rs` |
| 5 | `LOGICAL_RMID` | `rusty_wal/src/wal_records.rs` |

Payload layouts:

- `PAGE_IMAGE_RMID`: `block (u32 LE) || page bytes`
  (`rusty_wal/src/redo.rs:PageImage::encode`).
- Heap tags `HEAP_INSERT = 1`, `HEAP_UPDATE = 2`, `HEAP_DELETE = 3`:
  `rel (u32) || block (u32) || opaque tuple delta`
  (`rusty_wal/src/wal_records.rs:HeapRecord::encode`). The real heap records
  live in `rusty_heap/src/wal.rs` under the same rmid.
- Transaction tags `XACT_PREPARE = 0x10`, `XACT_COMMIT_PREPARED = 0x20`,
  `XACT_ABORT_PREPARED = 0x30`, `XACT_COMMIT = 0x40`
  (`rusty_wal/src/two_phase.rs`, `rusty_wal/src/commit_ts.rs:XACT_COMMIT`).
- `FPI_IMAGE = 1` (`rusty_wal/src/fpi.rs`).
- Logical messages `LOGICAL_MESSAGE = 1`: `len (u16) || UTF-8 message`
  (`rusty_wal/src/wal_records.rs:LogicalRecord`).

## 4. Compression

`WalCodec` (`rusty_wal/src/compression.rs:WalCodec`) has `compress` returning
`Option<Vec<u8>>` and `decompress(bytes, expected_len)`. Two codecs exist:

- `NoCompression` declines compression and errors on a compressed record.
- `RleCodec` (`RLE`): magic byte `b'R'`, then tokens
  `0, len(u16 LE), literal bytes` or `1, len(u16 LE), repeated byte`. Runs
  shorter than `RLE_MIN_RUN = 3` are literals; `RLE_MAX_CHUNK = u16::MAX`.

A payload is compressed only when
`compressed_len + 4 + MIN_COMPRESSION_SAVING <= payload_len`
(`rusty_wal/src/record.rs:WalRecord::encode_with`). The CRC covers the stored
bytes and is verified before decompression; the declared uncompressed length is
capped before any buffer is allocated. `WalStats` tracks records written,
compressed records, bytes saved and the raw/stored payload totals.

## 5. Full-page images

`rusty_wal/src/fpi.rs` provides the FPI machinery used to repair torn pages.

- `FullPageWrites` tracks the checkpoint LSN and a set of touched blocks; an
  image is produced only on the first touch of a block after a checkpoint
  (`FullPageWrites::image_for`).
- `FullPageImage` encoding:
  `magic 0x46504931 || version 1 || block (u32) || page_len (u16) ||
  chunk_count (u16)` followed by chunks `tag (u8) || len (u16) || data`.
  Zero runs of at least `MIN_HOLE_LEN = 16` become hole chunks with no data.
  `page_len` must be exactly 8192.
- Decode validates magic, version, chunk lengths, exact 8192-byte coverage and
  no trailing bytes. `apply` writes data chunks and zero-fills holes, repairing
  a torn page including its header.
- `FpiResourceManager` keeps pages in memory (`BTreeMap<u32, Page>`):
  `apply_image` skips when the page LSN is at or past the record LSN, else
  applies the image, sets the page LSN and refreshes its checksum. Counters are
  `applied`/`skipped`. The delta field is not processed.

The buffer pool's own FPI path is simpler:
`rusty_storage/src/wal.rs:encode_full_page_image` writes
`magic 0x46504931 || rel (u32) || block (u32) || 8192 page bytes` (12-byte
header), and the pool appends one when a dirty buffer has no registered LSN
before flushing it (`rusty_storage/src/buffer.rs:prepare_wal`).

## 6. Segments, naming and timelines

`rusty_wal/src/segment.rs`:

- `DEFAULT_SEGMENT_SIZE = 16 MiB`, `MAX_SEGMENT_SIZE = 1 GiB`, `LOG_SIZE = 4
  GiB`; the segment size must be non-zero, at most the maximum, and must evenly
  divide 4 GiB.
- File names are 24 uppercase hex digits `TTTTTTTTLLLLLLLLSSSSSSSS`
  (timeline, log, segment), with `segments_per_log = 4 GiB / segment_size`
  (256 at 16 MiB).
- Lifecycle suffixes: `.ready` (needs archival), `.sealed` (completed),
  `.tmp` (rotation in progress), `.done` (archived).
- `archive_ready` renames active to `.ready` and fsyncs the directory;
  `recycle` removes `.ready` if present, else the active file, fsyncs and
  treats a missing file as success.

The directory format marker (`rusty_wal/src/format.rs`) is a 16-byte
`wal-format` file: magic `0x5250_5746`, format version, CRC32C and zero reserved
bytes. This build writes version 2. A directory without the marker is treated
as legacy version 1 and still accepted; a newer version is rejected with
`Corrupt` before any segment is scanned. The marker is written atomically, so a
crash leaves either the legacy interpretation or a complete marker.

`TimelineId(u32)` uses `INVALID = 0`, `FIRST = 1` and prints as eight hex
digits (`rusty_wal/src/timeline.rs`). A timeline history file
`<timeline>.history` holds lines `timeline<TAB>LSN<TAB>reason`; malformed lines
are skipped on read, a missing file reads as empty, and writes are atomic.
There is no timeline creation or switching logic beyond naming and history
parsing: `WalConfig::with_timeline` only changes the segment-name prefix.

## 7. Control files

`ControlFile` (`rusty_wal/src/control.rs`) is exactly 64 bytes:

```
 0   4  magic 0x52504743
 4   4  version 1
 8   8  system identifier
 16  8  checkpoint LSN
 24  8  redo LSN
 32  4  timeline
 36  8  WAL segment size
 44  1  state
 45 15  reserved
 60  4  CRC32C over bytes 0..60
```

States are `Starting=0`, `Running=1`, `ShutDown=2`, `CrashRecovery=3`,
`InArchiveRecovery=4`. Decode validates magic, version, CRC, state and that
`(timeline, segment size)` is a valid naming scheme.

`AbControl` (`rusty_wal/src/ab_control.rs`) holds two 76-byte slots
(`AB_CONTROL_SIZE = 152`): generation `u64`, a 64-byte control file, and a slot
CRC over the first 72 bytes. `update` writes the non-newest slot with
generation + 1, so a torn write always leaves one readable copy.
`rusty_wal/src/fsutil.rs:write_atomic` writes `<name>.tmp`, fsyncs, renames and
fsyncs the parent directory.

## 8. Writer, durability and group commit

`WalConfig` (`rusty_wal/src/writer.rs`) holds `segment_size`, `timeline`,
`seal_segments` and `codec`. `WalWriter::create` creates the directory and
**truncates** segment 0. `WalWriter::open` scans the directory, repairs the tail
(§11), seeks to the end LSN, sets `write_lsn = flushed_lsn = end_lsn` and
returns the rebuilt index.

`append_record` fills in `prev` and `lsn` from writer bookkeeping, encodes with
the codec and appends. `flush_upto(lsn)`:

- rejects `lsn > write_lsn`;
- returns immediately when `lsn <= flushed_lsn`;
- otherwise `fdatasync`s every dirty segment and sets `flushed_lsn = lsn`.

The reported durable LSN can therefore understate what the fsyncs made durable.
Sealing keeps the dirty set to one segment.

`RelationFile` now distinguishes `fsync` from `fdatasync` through
`Disk::datasync` (file-backed disks call the real `fdatasync`). A benchmark
note matters here: appending to a WAL segment changes its size metadata, so
`fdatasync` is not automatically cheaper than `fsync`; the two should be
measured separately for appends and in-place overwrites on the target
filesystem (`rusty_storage::bench::sync_benchmark`).

`GroupCommitWriter` (`rusty_wal/src/group_commit.rs`) runs one writer thread:

```
client: reserve LSN -> enqueue CommitRequest -> wait(Completion)
writer: drain batch -> append each record -> one flush_upto(last_lsn)
        -> publish durable_lsn -> wake waiters
```

Defaults are 64 entries / 1 MiB per batch and 1024 entries / 8 MiB per queue
(`GroupCommitConfig`). `start` forces `seal_segments = true` so a barrier only
has the current segment to sync. A completion never returns before
`durable_lsn >= token.lsn`.

Segment rotation (`rusty_wal/src/rotation.rs:rotate_segment`) is ordered to be
crash-safe:

```
1 create next .tmp
2 fdatasync next
3 fdatasync current
4 close current
5 rename current -> .sealed
6 fsync directory
7 rename .tmp -> active
8 fsync directory
```

`RotationStep` exposes the eight post-step crash points for tests.

## 9. Two-phase commit and commit timestamps

2PC WAL payload: `kind info (u8) || gid_len (u16) || gid || subxid_count (u16)
|| subxids (u32 each)` (`rusty_wal/src/two_phase.rs:TwoPhaseRecord`). Decode
rejects unknown tags, bad UTF-8 and trailing bytes.

Prepared state lives in `pg_twophase/<xid>` named `{xid:08X}`:
`magic 0x32504631 || version 1 || xid || gid_len || gid || count || subxids ||
CRC32C` (`PreparedTransaction::encode`). Writes are atomic; reads verify the
embedded xid against the file name; listing accepts only eight-hex-digit
regular files.

`TwoPhaseCoordinator`:

- `prepare`: append `XACT_PREPARE`, flush, then write the prepared file.
- `commit_prepared` / `abort_prepared`: read the file, append the resolution
  record, flush, then remove the file.

`TwoPhaseManager` (rmid 3) recreates a missing prepare file on `Prepare` redo,
and removes it on commit/abort, recording `PreparedResolution`. A GID mismatch
with an existing file is `Corrupt`.

Commit timestamps (`rusty_wal/src/commit_ts.rs`): the `XACT_COMMIT` payload is
exactly 8 bytes, `i64` microseconds since the Unix epoch. The `pg_commit_ts`
SLRU entry is 20 bytes: timestamp `i64`, valid flag `u32` (`ENTRY_VALID = 1`),
slot `u32`, and a CRC32C over the first 16 bytes. Writes `fdatasync` the
segment and fsync the directory only when the segment is new. Note that
`TwoPhaseManager::redo` decodes every rmid-3 record as a `TwoPhaseRecord`, so an
`XACT_COMMIT` record (`info = 0x40`) is rejected there; the commit-timestamp
store has a separate `apply_record`.

## 10. Checkpoints

`CheckpointPolicy::plan` (`rusty_wal/src/control.rs`) establishes a baseline on
its first call, then triggers on WAL size (`max_wal_size`) or timeout.

A `CheckpointPlan`:

- covers `[last_checkpoint_lsn, current_lsn]`;
- splits the interval into exactly 8 batches;
- sets `redo_lsn = last_checkpoint_lsn`, `checkpoint_lsn = end_lsn =
  current_lsn`;
- returns a linear `pacing_delay` from `completion_target`.

`Checkpointer::complete_checkpoint` writes a control file with state `Running`
and marks the checkpoint completed. It writes **no WAL checkpoint record**.
The buffer pool's `BufferPool::checkpoint` (`rusty_storage/src/buffer.rs`) is a
separate mechanism: it records the durable WAL LSN as `redo_lsn`, flushes all
dirty buffers, and returns `Checkpoint { redo_lsn, end_lsn, flushed }`. The two
are not wired together in these crates; a server must do that.

`rusty_wal/src/checkpoint.rs` adds the durable checkpoint descriptor. A
`CheckpointManifest` carries a lineage (checkpoint id, parent, timeline,
cluster id, seed id), redo/end LSNs, segment size, creation time and server
version in a fixed 85-byte little-endian layout with a format version and
CRC32C; equal manifests serialize to identical bytes. `publish_checkpoint`
enforces the crash-safe order: data durable, then manifest (temp, fsync,
rename, directory fsync), then the control file, and only then WAL retirement
below the redo LSN. `recover_checkpoint` refuses to mix the two sources: it
reports `Installed`, `ManifestAhead` or `ControlAhead`, and fails closed when
the control checkpoint claims an LSN past the durable WAL end.

## 11. Replay, tail classification and crash recovery

`rusty_wal/src/replay.rs:replay_with_codec` is pure (no filesystem): it scans
records and returns `(Vec<WalRecord>, TailState)`, where `TailState` is
`Clean` or `Torn { valid_end }`. If a record fails to parse, it is treated as a
torn tail only when it is not a complete compressed record **and** no later byte
offset parses as a valid record; otherwise it is mid-log corruption
(`scan_bytes`, `find_later_valid`). `find_later_valid` tries every offset, so
its worst case is O(n²) on corrupt input.

`WalReader` (`rusty_wal/src/reader.rs`) reads sequentially across segments
(active or `.sealed`). It returns `None` at a missing next segment, a zeroed
22-byte header, or a short record; a checksum failure is an error, not `None`.

`rusty_wal/src/recovery.rs:scan_directory_with_codec` is the startup scan:

1. remove leftover `.tmp` files;
2. discover active/sealed segments and reject a gap in `0..=max_segment`;
3. read every segment into one `Vec<u8>` and scan from LSN 0;
4. classify the tail:
   - short non-final segment: if the scan is clean, delete stale later
     segments, else `Corrupt`;
   - torn tail in the active segment: truncate to `valid_end % segment_size`
     (delete when zero), delete later segments, fsync the directory;
   - torn tail in a sealed segment: fail closed; explicit repair is needed.

The resulting `WalIndex` keeps every decoded record plus `end_lsn` and `tail`;
`find` binary-searches by record LSN.

`RecoveryManager` (`rusty_wal/src/redo.rs`) dispatches by rmid from a
`BTreeMap<u8, Box<dyn ResourceManager>>`: `recover` skips records below
`redo_lsn`, applies the rest and advances `end_lsn` to each record's end.
`apply` suppresses duplicate LSNs and errors with
`UnknownResourceManager(rmid)` when no handler is registered. There is **no
undo pass and no analysis pass**: no transaction-status tracking, no
end-of-recovery checkpoint and no timeline switch.

### 11.1 Crash points covered

| crash point | handling |
|---|---|
| torn record in the active segment | truncate to last valid end |
| leftover `.tmp` from rotation | deleted on scan |
| stale segments after the valid end | deleted |
| torn control-file write | A/B slots with generations |
| torn data page after WAL flush | full-page image redo |
| crash between WAL flush and data write | redo from `redo_lsn` |

### 11.2 Not covered

- No undo: uncommitted changes must be rolled back by CLOG status, not by WAL.
- No analysis pass or transaction table; `redo_lsn` is caller-supplied.
- No timeline switching during recovery.
- No recovery orchestrator connecting `ControlFile::redo_lsn` to
  `RecoveryManager`; the caller wires it.
- The `prev` chain is never validated.

## 12. Archiver, summarizer and retention

`Archiver` (`rusty_wal/src/archiver.rs`):

- `prepare_ready` renames `.sealed` to `.ready` for segments not retained by a
  replication slot and not already `.ready`/`.done`;
- `archive_segment` runs `archive_command` through `sh -c`, expanding `%p`
  (path) and `%f` (file name), then renames `.ready` to `.done` on success;
- `restore_segment` returns an existing segment, else runs `restore_command`
  with `%p` as destination and verifies the file appeared;
- `ArchiveReport { prepared, archived, skipped, failed }`;
- `BackgroundArchiver` is a condvar-driven thread that runs one pass
  immediately and one final pass on stop.

There is no pruning of `.done` markers or `.ready` files in the archiver.

`WalSummarizer` (`rusty_wal/src/wal_summary.rs`) builds `SegmentSummary`
values: segment number, start/end LSN, and a map
`relation -> Vec<BlockRange>` with half-open ranges. The on-disk format is
`magic 0x53554D31 || version 1 || segment u64 || start/end LSN u64 ||
relation count u16 || per relation {rel u32, range count u16, (start u32,
end u32)*} || CRC32C`, saved as `{segment:08X}.summary` via atomic write.
`observe_record` understands heap records (relation/block) and FPI image
records (attributed to relation 0); other rmid/info pairs return `false`.
`merged_for_range` scans all loaded summaries; `merge_range` re-sorts per
insertion, which is quadratic for many inserts into one relation.

Retention (`rusty_wal/src/replication.rs`): `ReplicationSlots` is an in-memory
`BTreeMap<String, Lsn>`; `retained_segments` materializes the range from the
oldest slot through a given segment, and `can_recycle` allows recycling only
below that point. `RetentionPolicy` combines `wal_keep_size` with slots by
taking the minimum retained LSN. Slots are not persisted by this crate.

## 13. Concurrency rules

- One `WalWriter` is `&mut self`: appends and flushes are serialized by
  exclusive access.
- `GroupCommitWriter` reserves LSNs under a mutex, but only one writer thread
  performs appends and fsyncs; clients wait on condvars.
- The buffer pool never writes a data page before `flush_upto` reports the
  page's LSN durable; it holds the page pinned but releases the shard latch
  while the writer runs (`rusty_storage/src/buffer.rs`).
- `WalReader` and the recovery scan are single-threaded.
- `AbControl` writes one slot at a time so a reader can always pick the
  higher valid generation.

## 14. Security properties

- Length fields are validated before allocation (`peek_len`, the declared
  uncompressed length cap).
- CRC32C is verified before decompression or payload use.
- Segment names are generated from numeric timeline/log/segment fields, not
  from user text.
- Prepared-transaction files are matched against 8-hex-digit names and their
  embedded xid; a mismatch is an error.
- Control files and summaries carry magic, version and CRC and are rejected
  when any does not match.
- The WAL crate is safe Rust; file descriptors and fsyncs go through
  `rusty_sys`.
- `archive_command`/`restore_command` are executed as `sh -c`, so they are as
  trusted as the server configuration that supplies them.

## 15. Complexity notes

| operation | cost |
|---|---|
| record encode/decode | O(record bytes) |
| CRC32C | O(bytes) |
| group-commit batch | O(batch size), one fsync |
| `flush_upto` | one `fdatasync` per dirty segment |
| startup scan | O(total WAL bytes) time and memory |
| `WalIndex::find` | O(log n) |
| tail classification | O(n) best, O(n²) worst on corruption |
| `merge_range` | O(r) per insert, O(n²) for many |
| `retained_segments` | O(retained segments) memory |
| 2PC file list | O(files), reads each |
| commit-ts truncate | O(files) |

## 16. Known gaps

- **No undo pass.** `RecoveryManager` calls only `ResourceManager::redo`
  (`rusty_wal/src/redo.rs:RecoveryManager`).
- **No analysis phase or transaction table**; recovery starts at a
  caller-supplied `redo_lsn`.
- **No timeline switching or creation**; only naming and history parsing exist
  (`rusty_wal/src/timeline.rs`).
- **No WAL checkpoint record and no recovery orchestrator**; `Checkpointer`
  and `RecoveryManager` are unwired (`rusty_wal/src/control.rs`,
  `rusty_wal/src/redo.rs`).
- **`XACT_COMMIT` is not handled by `TwoPhaseManager::redo`**, which decodes
  every rmid-3 record as a 2PC record (`rusty_wal/src/two_phase.rs`).
- **Only `NoCompression` and `RleCodec` exist**; no LZ4/zstd codec is provided
  (`rusty_wal/src/compression.rs`).
- **No WAL page headers, segment headers, block references, backup blocks or
  record alignment** (`rusty_wal/src/record.rs:HEADER_SIZE`,
  `rusty_wal/src/writer.rs:WalWriter::write_bytes`).
- **`WalWriter::create` truncates segment 0** and rollover reuses a segment
  name with `truncate(true)`; correctness depends on archival/recycling having
  happened first (`rusty_wal/src/writer.rs`).
- **Replication slots, checkpoint policy and summaries are in-memory only**;
  nothing persists slots across restarts (`rusty_wal/src/replication.rs`).
- **No retention/cleanup of `.done` markers or `.summary` files**
  (`rusty_wal/src/archiver.rs`, `rusty_wal/src/wal_summary.rs`).
- **`archive_command`/`restore_command` always run through `sh -c`**,
  regardless of platform (`rusty_wal/src/archiver.rs`).
- **`prev` is never validated**, so a spliced or reordered log is not detected
  by the chain.
