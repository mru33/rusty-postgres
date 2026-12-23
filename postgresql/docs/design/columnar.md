# Columnar storage

This chapter documents `rusty_columnar`, the column-oriented table access
method: the part file format, row groups, encodings and the recipe cascade,
zone maps, Bloom filters, the token index, MVCC side chunks, delete vectors,
the stable row-id map, the row-store front, compaction and clustering,
statistics, the index bridge and the reported compression ratios.

The crate is `#![forbid(unsafe_code)]` and `#![deny(missing_docs)]`
(`rusty_columnar/src/lib.rs`). It is the default table access method for new
tables according to `docs/adr/0003-columnar-default.md`; `USING heap` opts out.

## 1. Part file format

A part is stored as a `rusty_storage::RelationFile` of 8 KiB pages. Page 0
starts with a 16-byte storage header (`rusty_columnar/src/part.rs`):

```
offset 0   8  PART_MAGIC = "RCPART01"
offset 8   8  blob length (u64 LE)
offset 16     blob bytes, continuing across pages
```

The page count is `(16 + blob_len).div_ceil(8192)` (`page_count`). The writer
creates the relation, writes every block and `fsync`s; the reader validates
the magic and that the actual block count matches the computed one
(`write_part_bytes`, `read_part_bytes`).

The blob itself is self-describing:

```
[ chunk data region ................................ ]
[ footer ............................................ ]
[ u32 LE CRC32C over (chunk data || footer) ......... ]
[ u64 LE footer length .............................. ]
```

Parsing checks that every chunk's `data_offset + stored_len` lies before the
footer (`parse_part_blob`).

### 1.1 Footer

`FOOTER_MAGIC = "RCLMNFTR"`, `PART_VERSION = 2`
(`rusty_columnar/src/part.rs:PartFooter::serialize`):

```
 8  FOOTER_MAGIC
 4  u32 version (= 2)
 4  u32 column_count
 8  u64 total_rows
 4  u32 vacuum_horizon        (0 = never vacuumed)
 4  u32 row_group_count
    per row group:
      8  u64 first_row       (contiguous from 0)
      8  u64 row_count
      4  u32 chunk_count     (= column_count)
         one descriptor per column, in column order
      1  u8  mvcc flag; if 1: descriptors for xmin, xmax, cid
    varint delete_vector.len()   (= total_rows)
    varint delete_bytes_len
    delete vector bytes
 1  u8 statistics flag; if 1: TableStatistics
```

Parsing rejects trailing bytes, a non-contiguous row-group directory, a
directory that does not cover `total_rows`, out-of-order chunk columns and a
delete-vector length that differs from `total_rows` (`PartFooter::parse`).

### 1.2 Chunk descriptor

Field order (`write_descriptor`, `read_descriptor`):

```
4  u32 column
1  u8  ColumnKind tag (0..10)
1  u8  Recipe tag
1  u8  LZ4 flag (0/1)
8  u64 data_offset
8  u64 raw_len
8  u64 encoded_len
8  u64 stored_len
8  u64 null_count
   ZoneMap: min bound, max bound
1  u8 bloom flag; if 1: varint bit_len, u8 hashes, varint byte_len, bits
1  u8 token flag; if 1: TokenIndex
```

Invariants checked on read: `null_count <= row_count`; `stored_len <=
encoded_len`; with LZ4 `stored_len < encoded_len`, without it
`stored_len == encoded_len` (`read_descriptor`).

### 1.3 Row groups

A row group (stripe) is one chunk per user column plus three MVCC chunks,
covering `row_count` rows. There is no separate stripe index or page index:
the row-group directory is the index. The group size is the table's
`target_rows` (default `65_536`, `TableOptions::default`). Chunk data is
appended in column order, then MVCC, so offsets are sequential (`build_part`,
`append_encoded`).

Part files are named `part-{id:020}.rcp`; discovery parses the numeric id
(`part_path`, `part_id_from_name`).

## 2. Encodings and the recipe cascade

Eight tagged integer codecs (`rusty_columnar/src/lib.rs:Codec`):

```
tag 1 Varint          tag 5 DeltaOfDelta
tag 2 BitPack         tag 6 Rle
tag 3 FrameOfReference tag 7 Dictionary
tag 4 Delta           tag 8 Gorilla
```

`encode_best` tries all eight and keeps the strictly smallest payload, ties to
the lowest tag. The table path does not use it; it uses the kind-specific
candidate list.

`Recipe` mirrors those tags and adds `Fsst = 200` and `Lz4 = 201`
(`rusty_columnar/src/column.rs`). `CompressionPolicy` is `Auto = 0`,
`None = 1`, `Lz4 = 2`.

Candidate order per column kind (also the tie-break order, `candidates`):

| kind | candidates |
|---|---|
| Bool, Int2, Int4, Int8 | Dictionary, Rle, FrameOfReference, BitPack, Delta, DeltaOfDelta |
| Float4, Float8 | the same six plus Gorilla |
| Text, Json, Jsonb | Fsst |
| Bytea | Lz4 |
| Null | Varint |

`encode_chunk_with` encodes every candidate and keeps the first strictly
smaller body, so equal sizes keep the earlier candidate. The winner is recorded
as the descriptor's recipe tag plus the LZ4 boolean.

Codec details:

- **Varint**: unsigned LEB128; signed values use ZigZag
  (`rusty_columnar/src/varint.rs`).
- **BitPack**: FastLanes-style interleaving with `VECTOR_VALUES = 1024` and
  `LANES = 64`; value `i` goes to lane `i % 64`, each lane packed LSB-first.
  Payload is `varint count, u8 width, packed`; unpacking requires exactly
  `ceil(count*width/8)` bytes (`rusty_columnar/src/bitpack.rs`).
- **FrameOfReference**: `varint base (= min), u8 width, varint count, packed
  deltas` (`rusty_columnar/src/frame.rs`).
- **Delta / DeltaOfDelta**: first value verbatim, then ZigZag deltas (or
  delta-of-delta), all wrapping 64-bit (`rusty_columnar/src/delta.rs`).
- **Rle**: `(value, run)` varint pairs; a zero run is corrupt
  (`rusty_columnar/src/rle.rs`).
- **Dictionary**: first-appearance-ordered dictionary,
  `varint dict_len, entries, varint value_count, u8 width, packed codes`
  (`rusty_columnar/src/dictionary.rs`).
- **Gorilla**: `varint count`, first value as 8 LE bytes, then a bit stream:
  1 bit zero/non-zero XOR, 1 bit new-window, then either `6-bit leading +
  6-bit (len-1) + meaningful bits` or reuse of the previous window
  (`rusty_columnar/src/gorilla.rs`).
- **FSST**: greedy table of at most 254 symbols of at most 8 bytes; codes are
  one byte, `0` escapes a literal byte. Table candidates are substrings of
  length 2..8 seen at least twice, ranked by `count * (len-1)`, then length,
  then bytes (`rusty_columnar/src/fsst.rs`).
- **LZ4**: raw block only, 16-bit hash table, `MIN_MATCH = 4`,
  `MAX_OFFSET = u16::MAX`, greedy matcher (`rusty_columnar/src/lz4.rs`).

Null handling: when `null_count > 0`, a dense LSB-first null bitmap of
`ceil(row_count/8)` bytes is prepended to the recipe body; it is not itself a
recipe (`encode_chunk_with`, `rusty_columnar/src/bitmap.rs`).

LZ4 stage: applied after the recipe unless the recipe is already LZ4, the
payload is empty, or the policy is `None`. With `Auto` the threshold is
`min_gain` clamped to `[0, 1]`; with `Lz4` it is 0. It is applied when
`gain > threshold`, or when `threshold == 0 && compressed < payload`
(`maybe_lz4`). The default `min_compression_gain` is `0.0`
(`TableOptions::default`).

## 3. Zone maps

`ZoneMap { min: Option<ZoneValue>, max: Option<ZoneValue> }` where `ZoneValue`
is `Bool`, `Int(i64)`, `Float(f64)` or `Text(String)`
(`rusty_columnar/src/column.rs`). Each bound serializes as a tag byte
(1 Bool, 2 Int, 3 Float, 4 Text) plus payload, or one `0` byte when absent.

Construction per type (`zone_map`):

- Bool: min is the AND of all values, max the OR.
- Int2/Int4/Int8: min/max as `i64` over the encoded value.
- Float4/Float8: min/max as `f64`, NaN skipped; all-NaN gives an empty map.
- Text/Json/Jsonb: lexicographic min/max of the strings (binary collation).
- Bytea and Null: always empty.

Null counts live in the descriptor (`null_count`), not in the zone map.

Pruning (`rusty_columnar/src/table.rs:zone_may_match`,
`predicates_prune_zone`): `IsNull` never prunes; `IsNotNull` prunes only an
empty map; an empty map prunes every comparison. `Eq` needs
`min <= v <= max`, `Lt` needs `min < v`, `Le` needs `min <= v`, `Gt` needs
`max > v`, `Ge` needs `max >= v`, `Between(lo, hi)` needs
`max >= lo && min <= hi`, `In` is any `Eq`, and `LikePrefix` uses text bounds.
Only projected columns are checked.

## 4. Bloom filters

`DEFAULT_FALSE_POSITIVE_RATE = 0.01` (`rusty_columnar/src/bloom.rs`). For `n`
expected rows and rate `p` (clamped to `[1e-6, 0.5]`, default when non-finite
or <= 0):

```
m       = ceil(-(n ln p) / (ln 2)^2)
bit_len = max(m, 8)
k       = round((m/n) ln 2), clamped to 1..=16
```

Hashing is FNV-1a 64 seeded with the column-kind tag, then `splitmix64`.
Double hashing: `second = splitmix64(first ^ 0x9e3779b97f4a7c15) | 1`,
`index_i = (first + i*second) % bit_len`. The tag separates value domains.

Serialization: `varint bit_len, u8 hashes, varint byte_len, bits`;
`from_raw` enforces `bit_len > 0`, `1 <= hashes <= 16` and the exact bit-array
length. Bloom filters are built for every chunk with at least one storable
value and prune **only `Eq` predicates** (`build_bloom`, `bloom_prunes`). The
false-positive formula sizes the filter; the test bounds the observed rate
empirically.

## 5. Token index

`tokenize` splits text into lowercase alphanumeric runs
(`rusty_columnar/src/token.rs`). `TokenIndex { rows, postings:
BTreeMap<String, Vec<u32>> }` is built for Text/Json/Jsonb chunks from
`(row, text)` pairs, with sorted, deduplicated posting lists
(`build_token_index`, `TokenIndex::build`).

Format (`TokenIndex::encode`): `varint rows`, `varint token_count`, then per
token `varint token_len, bytes, varint posting_count`, then delta-encoded
varint row numbers. Decode validates UTF-8, monotonic in-range rows, unique
tokens and a posting count no larger than `rows`.

`TokenQuery` is `Token`, `And`, `Or` or `Not`. `may_match` is the conservative
test used to prune a whole chunk (`token_prunes`); `must_match` is its dual for
`Not`; exactness per row is rechecked with `query.matches(text)` after
decoding (`row_matches_token_queries`).

## 6. MVCC side chunks, delete vectors, row map

### 6.1 MVCC chunks

`MvccChunks` holds three ordinary descriptors (`xmin`, `xmax`, `cid`) encoded
as `Datum::Int8` columns with the same recipe cascade, at descriptor columns
`column_count`, `+1`, `+2` (`rusty_columnar/src/part.rs:MvccChunks`,
`encode_meta`). Raw cost is 24 bytes per row (3 x 8) before compression.

`RowVersion { row, xmin, xmax, cid }` builds a `HeapTupleHeader`, sets the
frozen flag when `xmin == FROZEN`, and calls `mark_deleted(xmax, cid)` when
`xmax` is valid (`rusty_columnar/src/table.rs:RowVersion`).

Visibility: a version is invisible if `xmax == FROZEN`; otherwise
`header().visibility(snapshot, clog, current_xid) == Visible` (`version_visible`).
`scan_mvcc` cross-checks the per-row `xmax` against the delete vector and fills
it in from the delete vector when the chunk value is invalid.

### 6.2 Delete vector

`DeleteVector` is **sparse**, not a bitmap: a length plus a `BTreeMap<u32,
u32>` from row position to deleting `xmax` (`rusty_columnar/src/bitmap.rs`).
Encoding: `varint count`, then `(varint row, varint xmax)` pairs; rows must be
strictly increasing, in range, and `xmax != 0`.

Non-MVCC deletes mark `TransactionId::FROZEN`; MVCC deletes record the real
xid. Non-MVCC scans simply skip positions present in the vector.

### 6.3 Vacuum horizon

`vacuum_horizon` is the minimum over live snapshots of
`min(snapshot.xmin, xip ids)`, falling back to `FIRST_NORMAL`; it is returned
as `FreezeHorizon::new(oldest, oldest)` (`rusty_columnar/src/table.rs`).

`vacuum_mvcc_statuses` removes rows whose `xmin` aborted, removes versions with
`xmax == FROZEN`, clears aborted `xmax`, removes committed deletes at or below
the horizon, and freezes committed rows without `xmax` at or below the horizon.

### 6.4 Stable row ids

`StableRowId(u64)` maps to `RowId { part: u64, row: u32 }`, with
`RowId::ROW_STORE = 0` (`rusty_columnar/src/rowmap.rs`). The map persists as
`rowids.map` with magic `RCMAP001`, a `u64 next` counter, varint
`(stable, part, row)` entries and a CRC32C trailer. Row-store entries are
excluded when persisting (`RowIdMap::without_row_store`).

## 7. Table API and the row-store front

`TableAm` (`rusty_columnar/src/table.rs`) exposes `scan`, `insert`, `update`,
`delete`, `vacuum` and `analyze`.

- **Row-store front**: an in-memory `RowStore { rows: Vec<Option<StoredRow>> }`
  -- an append-only vector with tombstoned slots, not a persisted memtable.
  Non-MVCC `insert` stores a legacy version (frozen `xmin`, invalid `xmax`,
  first `cid`); `insert_mvcc` requires a normal xid.
- **Flush policy**: none is automatic. `flush()` writes *all* row-store
  versions as one part, clears the store, updates and persists the row map
  (`ColumnarTable::flush`). `BulkWriter` flushes at `target_rows`, splitting
  into one part per slice.
- **Scan**: parts in id order, then the row store. Pruning per row group is
  tried in order: user zone filter, predicate zone maps, token index, Bloom
  filter; counters record which one pruned. Projection and `batch_size`
  control output; `RowId.row` is the global row within the part (`scan_mvcc`).
- **Update**: non-MVCC is delete + insert legacy; MVCC is `delete_mvcc` +
  `insert_mvcc`.
- **Delete**: a row-store slot becomes `None`, or the part's delete vector is
  marked and the whole part file is rewritten (`Part::rewrite_footer`).
- **Vacuum** (non-MVCC): if any delete vector is non-empty, all parts are
  rewritten into one, dropping versions with `xmax == FROZEN`.

## 8. Compaction, clustering and the background worker

Compaction is a full merge, not leveled or tiered: `compact()` collects all
part entries, filters out only `xmax == FROZEN`, deletes every part file and
writes one new part (`ColumnarTable::compact`). `cluster_by` does the same plus
stores the new `sorted_by` in `table.meta`; `reencode` does the same while
changing the compression policy.

`compact_background` flushes, vacuums when any part's dead fraction exceeds
`dead_fraction` (default `0.2`), then merges when
`parts >= max(min_parts, 2)` (default `min_parts = 2`)
(`CompactionOptions`).

Sorting uses `SortKey { column, direction, nulls }` with typed comparison,
falling back to text (`compare_sort_value`, `compare_datum`).

`CompactionWorker` spawns thread `columnar-compaction`, receives `Run`/`Stop`
over an mpsc channel, locks `Arc<Mutex<ColumnarTable>>`, calls
`compact_background`, replies on a channel, and tracks `runs`, `failures` and
`last`. `Drop` stops and joins it (`rusty_columnar/src/worker.rs`).

## 9. Statistics and the stats view

`ColumnStatistics::from_values` (`rusty_columnar/src/statistics.rs`) computes:

- null fraction;
- exact distinct count capped by `DISTINCT_CAP = 4096`, with
  `distinct_is_exact`;
- MCVs: top `MCV_LIMIT = 10` by frequency, ties by value;
- text-rendered min/max;
- an equi-depth histogram with `HISTOGRAM_BUCKETS = 10` buckets, each carrying
  its upper-bound text and bucket size.

`TableStatistics { row_count, columns }` is encoded into a footer when
present. `analyze` scans every column, computes `TableStatistics::from_columns`
and writes the same statistics into **every** part footer via
`rewrite_footer`; `statistics()` returns the first part's copy
(`TableAm::analyze`, `ColumnarTable::statistics`).

`StatsView` materializes the `rustycolumnar_stats` view with 10 columns:
`part, rows, raw_bytes, encoded_bytes, stored_bytes, compression_ratio,
recipes, zone_map_effectiveness, delete_vector_bytes, mvcc_bytes`, rendered as
TSV or as a `SELECT` statement (`rusty_columnar/src/stats_view.rs`).

## 10. Index bridge

`IndexBridge` (`rusty_columnar/src/index.rs`) maps index TIDs to stable row
ids: `Tid::new(stable.as_u64())` and back. `resolve_tid` looks up the current
physical `RowId` in the row-id map. `visible_stable_ids` runs
`ColumnarTable::visible_tids` (an empty-projection MVCC scan collecting row
ids) and intersects it with map entries. `resolve` rechecks candidate TIDs,
preserving TID order and deduplicating.

The table itself does **not** maintain index entries on insert or delete; it
exposes `row_id_map()`, `visible_tids` and stable ids only.

## 11. Compression statistics

Per column (`rusty_columnar/src/part.rs:ColumnStats`): `raw_bytes`,
`encoded_bytes` (after the recipe, before LZ4), `compressed_bytes` (after LZ4),
attributed `stored_bytes`, the recipe list in row-group order, `lz4_chunks`,
and `compression_ratio = raw/encoded` (1.0 when empty).

Per part (`PartStats::from_footer`): totals, MVCC raw/encoded/stored bytes,
delete-vector bytes, `zone_map_effectiveness` (fraction of chunks with a
non-empty zone map) and `compression_ratio = total_raw/total_encoded`.
`stored_ratio` is `raw/stored`; `metadata_overhead` is MVCC stored over user
compressed bytes; `metadata_bytes_per_row` divides MVCC stored by rows.
Footer/page overhead is distributed across columns proportionally to
compressed bytes, with the remainder to the last column.

## 12. Error taxonomy

`CodecError` (`rusty_columnar/src/error.rs`): `Corrupt(String)`, `Truncated`,
`InvalidBitWidth`, `TooLarge`, `Overflow`.

`TableError`: `Codec`, `Storage`, `Mvcc`, `Io`, `Corrupt(String)`,
`InvalidRow(String)`, `UnsupportedType(String)`, `NotFound(String)`, with
`From` conversions for each source error. Decoders return errors instead of
panicking on arbitrary bytes (for example `bitpack::try_unpack`,
`lz4::decompress`).

## 13. Concurrency rules

- Rust aliasing is the primary rule: scans take `&self`, mutations take
  `&mut self` (`TableAm`).
- The background worker serializes table access through
  `Arc<Mutex<ColumnarTable>>`; a poisoned lock is reported as an error and
  stats locks recover from poisoning.
- There is **no file locking and no atomic publication**: parts are written
  directly with `RelationFile::create(path)` plus `fsync`, metadata with
  `std::fs::write`, and footer updates rewrite the whole part file in place
  (`write_part_bytes`, `write_meta`, `persist_row_map`, `Part::rewrite_footer`).
- Scans read each part's whole blob into memory; a concurrent in-place footer
  rewrite is not coordinated by this layer.

## 14. Security properties

- Bounds-checked decoding everywhere: descriptor invariants, footer coverage,
  chunk offsets before the footer, varint lengths, bit widths, posting lists.
- Magic, version and CRC32C protect the part blob, row-id map and statistics
  footers.
- The crate is safe Rust; no raw pointers or FFI.
- Text decoding validates UTF-8 before building tokens.
- Bloom and token indexes are advisory only; exact predicates are rechecked
  after decoding, so a false positive cannot change query results.

## 15. Complexity notes

| operation | cost |
|---|---|
| encode a chunk | O(candidates x rows) |
| decode a chunk | O(rows) per codec |
| zone-map build | O(rows) |
| Bloom build | O(rows x k) |
| token index build | O(text bytes) |
| scan pruning | O(row groups x projected columns) |
| MVCC visibility | O(rows) header checks |
| delete vector mark | O(log deleted) |
| compaction | O(total rows), full rewrite |
| analyze | O(total rows), footer rewrite per part |
| row-id resolve | O(candidates log map) |

## 16. Known gaps

- **No index maintenance**: only the bridge and stable-id map exist; inserts
  and deletes never update an index (`rusty_columnar/src/index.rs`,
  `TableAm::insert`).
- **Unflushed row store is not durable**: `open` starts with an empty
  `RowStore` while `rowids.map` may still contain row-store entries; only
  parts survive reopen (`ColumnarTable::open`).
- **No atomic file replacement or crash recovery**: compaction and vacuum
  delete every part before writing the replacement (`compact`,
  `vacuum_mvcc_statuses`).
- **Full rewrites only**: compaction, clustering and re-encoding always merge
  everything into a single part; `parts_removed` is hard-coded to 0 there.
- **Bytea has no zone map**, so it cannot be pruned (`column.rs:zone_map`).
- **Null counts are not used for pruning**; only zone-map bounds, token
  indexes and Bloom filters are consulted (`scan_mvcc`).
- **Bloom filters only help `Eq`** (`bloom_prunes`).
- **The token index is built unconditionally** for every text/json/jsonb
  chunk, regardless of queries (`build_token_index`).
- **Pruning is row-group granularity only**; there is no page-level zone map
  or page index (`part.rs:RowGroupDirectory`).
- **Row ids are `u32` inside a part** while row counts are `u64`; scans cast
  `global_row as u32` (`scan_mvcc`, `RowId`).
- **Statistics are duplicated into every footer**, not merged per part, and
  `statistics()` returns the first copy found (`TableAm::analyze`).
- **`DeleteVector::mark` returns `true` only for a new entry**, even when it
  overwrites an existing `xmax` (`bitmap.rs`).
- **Bit-packing is scalar**: the lane layout is SIMD-friendly but the
  bit writer/reader work bit by bit (`bits.rs`).
- **`encode_best` is not used by the table path**; the table uses the
  kind-specific candidate list (`lib.rs`, `column.rs:candidates`).
