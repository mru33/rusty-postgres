//! End-to-end tests of the columnar table access method.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::part::{self, ParsedPart};
use rusty_columnar::{
    ChunkDescriptor, ColumnKind, ColumnarTable, DeleteVector, PartFooter, Recipe, Row, RowBatch,
    RowGroupDirectory, RowId, ScanRequest, ScanStats, TableAm, TableOptions, ZoneMap, ZoneValue,
};
use rusty_types::Datum;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusty_columnar_{prefix}_{}_{sequence}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn table(columns: usize, target_rows: usize) -> (TempDir, ColumnarTable) {
    let dir = TempDir::new("table");
    let options = TableOptions {
        target_rows,
        batch_size: 2,
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), columns, options).expect("create table");
    (dir, table)
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn run_batches(table: &ColumnarTable, request: ScanRequest) -> (Vec<RowBatch>, ScanStats) {
    let mut scan = table.scan(&request).expect("scan");
    let mut batches = Vec::new();
    while let Some(batch) = scan.next_batch().expect("next batch") {
        batches.push(batch);
    }
    let stats = scan.stats().clone();
    (batches, stats)
}

fn run_scan(table: &ColumnarTable, request: ScanRequest) -> (Vec<Row>, ScanStats) {
    let (batches, stats) = run_batches(table, request);
    let rows = batches.into_iter().flat_map(|batch| batch.rows).collect();
    (rows, stats)
}

fn all_rows(table: &ColumnarTable, columns: usize) -> Vec<Row> {
    run_scan(table, ScanRequest::all(columns).with_batch_size(3)).0
}

#[test]
fn empty_table_scans_and_reopens() {
    let (dir, mut table) = table(2, 4);
    assert_eq!(table.part_count(), 0);
    let (rows, stats) = run_scan(&table, ScanRequest::all(2));
    assert!(rows.is_empty());
    assert_eq!(stats.row_groups_scanned, 0);
    assert_eq!(table.flush().expect("flush"), 0);
    assert_eq!(table.part_count(), 0);
    drop(table);
    let reopened = ColumnarTable::open(dir.path()).expect("open");
    assert_eq!(reopened.column_count(), 2);
    assert_eq!(reopened.part_count(), 0);
}

#[test]
fn zero_columns_are_rejected() {
    let dir = TempDir::new("zero");
    assert!(ColumnarTable::create(dir.path(), 0, TableOptions::default()).is_err());
}

#[test]
fn insert_and_scan_row_store() {
    let (_dir, mut table) = table(2, 4);
    let ids = table
        .insert(&[
            vec![int(1), Datum::Text("a".into())],
            vec![int(2), Datum::Text("b".into())],
        ])
        .expect("insert");
    assert_eq!(ids.len(), 2);
    assert!(ids.iter().all(|id| id.is_row_store()));
    assert_eq!(table.row_store_rows(), 2);
    let rows = all_rows(&table, 2);
    assert_eq!(
        rows,
        vec![
            vec![int(1), Datum::Text("a".into())],
            vec![int(2), Datum::Text("b".into())],
        ]
    );
}

#[test]
fn deleting_row_store_rows_releases_their_stable_ids() {
    let (_dir, mut table) = table(1, 4);
    let ids = table.insert(&[vec![int(1)], vec![int(2)]]).expect("insert");
    assert_eq!(table.row_id_map().len(), 2);
    assert_eq!(table.delete(&ids).expect("delete"), 2);
    assert_eq!(table.row_store_rows(), 0);
    assert!(table.row_id_map().is_empty());
    // The emptied tail is reclaimed, so the next insert restarts at slot 0.
    let next = table.insert(&[vec![int(3)]]).expect("insert");
    assert_eq!(next[0].row, 0);
}

#[test]
fn flush_creates_part_and_preserves_rows() {
    let (_dir, mut table) = table(1, 2);
    table
        .insert(&(0..5).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    assert_eq!(table.flush().expect("flush"), 5);
    assert_eq!(table.part_count(), 1);
    assert_eq!(table.row_store_rows(), 0);
    assert_eq!(table.parts()[0].row_count(), 5);
    assert_eq!(table.parts()[0].footer().row_groups.len(), 3);
    assert_eq!(
        all_rows(&table, 1),
        (0..5).map(|value| vec![int(value)]).collect::<Vec<_>>()
    );
}

#[test]
fn reopen_reads_flushed_parts() {
    let dir = TempDir::new("reopen");
    let options = TableOptions {
        target_rows: 3,
        batch_size: 2,
        ..TableOptions::default()
    };
    {
        let mut table = ColumnarTable::create(dir.path(), 2, options).expect("create table");
        table
            .insert(&[
                vec![int(1), Datum::Text("one".into())],
                vec![int(2), Datum::Text("two".into())],
                vec![int(3), Datum::Text("three".into())],
            ])
            .expect("insert");
        table.flush().expect("flush");
    }
    let table = ColumnarTable::open(dir.path()).expect("open");
    assert_eq!(table.part_count(), 1);
    assert_eq!(
        all_rows(&table, 2),
        vec![
            vec![int(1), Datum::Text("one".into())],
            vec![int(2), Datum::Text("two".into())],
            vec![int(3), Datum::Text("three".into())],
        ]
    );
}

#[test]
fn codec_roundtrip_through_part_format() {
    let (_dir, mut table) = table(7, 3);
    let rows = vec![
        vec![
            int(-5),
            Datum::Float8(1.5),
            Datum::Bool(true),
            Datum::Text("hello".into()),
            Datum::Json("{\"a\":1}".into()),
            Datum::Jsonb("{\"b\":2}".into()),
            Datum::Bytea(vec![0, 1, 2, 255]),
        ],
        vec![
            int(7),
            Datum::Float8(-2.25),
            Datum::Bool(false),
            Datum::Text("world".into()),
            Datum::Json("[]".into()),
            Datum::Jsonb("null".into()),
            Datum::Bytea(vec![]),
        ],
        vec![
            int(0),
            Datum::Float8(0.0),
            Datum::Bool(true),
            Datum::Text(String::new()),
            Datum::Json("{}".into()),
            Datum::Jsonb("{}".into()),
            Datum::Bytea(vec![9; 40]),
        ],
    ];
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(all_rows(&table, 7), rows);
}

#[test]
fn all_null_column_roundtrips() {
    let (_dir, mut table) = table(2, 2);
    table
        .insert(&[
            vec![int(1), Datum::Null],
            vec![int(2), Datum::Null],
            vec![int(3), Datum::Null],
        ])
        .expect("insert");
    table.flush().expect("flush");
    let rows = all_rows(&table, 2);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row[1] == Datum::Null));
    let stats = &table.part_stats()[0];
    assert_eq!(stats.columns[1].null_count, 3);
    assert_eq!(stats.columns[1].raw_bytes, 0);
}

#[test]
fn projection_only_reads_requested_columns() {
    let (_dir, mut table) = table(3, 2);
    table
        .insert(
            &(0..5)
                .map(|value| vec![int(value), int(value * 10 + 1), int(value * 100)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    let (rows, stats) = run_scan(&table, ScanRequest::project(&[1]).with_batch_size(2));
    assert_eq!(rows.len(), 5);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.len(), 1);
        assert_eq!(row[0], int(index as i64 * 10 + 1));
    }
    assert!(!stats.columns_decoded.is_empty());
    assert!(stats.columns_decoded.iter().all(|&column| column == 1));
    assert_eq!(stats.chunks_decoded, 3);
}

#[test]
fn zone_map_pruning_skips_row_groups() {
    let (_dir, mut table) = table(1, 4);
    table
        .insert(&(0..12).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    assert_eq!(table.parts()[0].footer().row_groups.len(), 3);
    let request = ScanRequest::all(1).with_zone_filter(|column, zone| {
        if column != 0 {
            return true;
        }
        match (&zone.min, &zone.max) {
            (Some(ZoneValue::Int(min)), Some(ZoneValue::Int(max))) => *max >= 5 && *min <= 10,
            _ => true,
        }
    });
    let (rows, stats) = run_scan(&table, request);
    assert_eq!(stats.row_groups_pruned, 1);
    assert_eq!(stats.row_groups_scanned, 3);
    assert_eq!(rows.len(), 8);
}

#[test]
fn dictionary_level_filtering_is_used_for_low_cardinality() {
    let (_dir, mut table) = table(1, 1000);
    let values: Vec<Row> = (0..1000)
        .map(|index| vec![int(1_000_000 * (index % 4 + 1))])
        .collect();
    table.insert(&values).expect("insert");
    table.flush().expect("flush");
    let chunk = &table.parts()[0].footer().row_groups[0].chunks[0];
    assert_eq!(chunk.recipe, Recipe::Dictionary);
    let request = ScanRequest::all(1).with_value_filter(|_, value| match value {
        Datum::Int8(number) => *number <= 2_000_000,
        _ => true,
    });
    let (rows, _) = run_scan(&table, request);
    assert_eq!(rows.len(), 500);
    assert!(
        rows.iter()
            .all(|row| matches!(row[0], Datum::Int8(value) if value <= 2_000_000))
    );
}

#[test]
fn delete_vector_hides_rows_and_persists() {
    let dir = TempDir::new("delete");
    let mut table = ColumnarTable::create(
        dir.path(),
        1,
        TableOptions {
            target_rows: 3,
            batch_size: 2,
            ..TableOptions::default()
        },
    )
    .expect("create");
    table
        .insert(&(0..6).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let (batches, _) = run_batches(&table, ScanRequest::all(1));
    let ids: Vec<RowId> = batches
        .iter()
        .flat_map(|batch| batch.row_ids.iter().copied())
        .collect();
    assert_eq!(ids.len(), 6);
    assert_eq!(table.delete(&ids[..2]).expect("delete"), 2);
    assert_eq!(all_rows(&table, 1).len(), 4);
    assert_eq!(table.part_stats()[0].deleted_rows, 2);
    drop(table);
    let reopened = ColumnarTable::open(dir.path()).expect("open");
    assert_eq!(all_rows(&reopened, 1).len(), 4);
}

#[test]
fn deleting_twice_counts_once() {
    let (_dir, mut table) = table(1, 4);
    let ids = table.insert(&[vec![int(1)]]).expect("insert");
    assert_eq!(table.delete(&ids).expect("delete"), 1);
    assert_eq!(table.delete(&ids).expect("delete"), 0);
    assert!(all_rows(&table, 1).is_empty());
}

#[test]
fn deleting_an_unknown_part_row_errors() {
    let (_dir, mut table) = table(1, 4);
    let id = RowId { part: 99, row: 0 };
    assert!(table.delete(&[id]).is_err());
}

#[test]
fn update_is_delete_plus_insert_in_the_row_store() {
    let (_dir, mut table) = table(1, 2);
    table.insert(&[vec![int(1)]]).expect("insert");
    table.flush().expect("flush");
    let (batches, _) = run_batches(&table, ScanRequest::all(1));
    let id = batches[0].row_ids[0];
    assert_eq!(table.update(&[(id, vec![int(9)])]).expect("update"), 1);
    assert_eq!(all_rows(&table, 1), vec![vec![int(9)]]);
    assert_eq!(table.row_store_rows(), 1);
    assert_eq!(table.part_stats()[0].deleted_rows, 1);
    table.flush().expect("flush");
    assert_eq!(all_rows(&table, 1), vec![vec![int(9)]]);
}

#[test]
fn compaction_merges_parts_and_preserves_rows() {
    let (_dir, mut table) = table(1, 2);
    table
        .insert(&(0..3).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    table
        .insert(&(3..5).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    assert_eq!(table.part_count(), 2);
    let stats = table.compact().expect("compact");
    assert_eq!(stats.parts_before, 2);
    assert_eq!(stats.parts_after, 1);
    assert_eq!(stats.rows_after, 5);
    assert_eq!(table.part_count(), 1);
    assert_eq!(
        all_rows(&table, 1),
        (0..5).map(|value| vec![int(value)]).collect::<Vec<_>>()
    );
}

#[test]
fn compaction_drops_deleted_rows() {
    let (_dir, mut table) = table(1, 2);
    table
        .insert(&(0..4).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let (batches, _) = run_batches(&table, ScanRequest::all(1));
    let ids: Vec<RowId> = batches
        .iter()
        .flat_map(|batch| batch.row_ids.iter().copied())
        .take(2)
        .collect();
    table.delete(&ids).expect("delete");
    let stats = table.compact().expect("compact");
    assert_eq!(stats.rows_removed, 2);
    assert_eq!(stats.rows_after, 2);
    assert_eq!(all_rows(&table, 1), vec![vec![int(2)], vec![int(3)]]);
}

#[test]
fn vacuum_reclaims_deleted_rows() {
    let (_dir, mut table) = table(1, 4);
    table
        .insert(&(0..6).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let (batches, _) = run_batches(&table, ScanRequest::all(1));
    let ids: Vec<RowId> = batches
        .iter()
        .flat_map(|batch| batch.row_ids.iter().copied())
        .take(2)
        .collect();
    table.delete(&ids).expect("delete");
    let stats = table.vacuum().expect("vacuum");
    assert_eq!(stats.parts_rewritten, 1);
    assert_eq!(stats.rows_removed, 2);
    assert_eq!(all_rows(&table, 1).len(), 4);
    assert_eq!(
        table
            .part_stats()
            .iter()
            .map(|stats| stats.deleted_rows)
            .sum::<u64>(),
        0
    );
}

#[test]
fn footer_corruption_is_detected() {
    let dir = TempDir::new("corrupt");
    let mut table = ColumnarTable::create(
        dir.path(),
        1,
        TableOptions {
            target_rows: 4,
            batch_size: 2,
            ..TableOptions::default()
        },
    )
    .expect("create");
    table.insert(&[vec![int(1)], vec![int(2)]]).expect("insert");
    table.flush().expect("flush");
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let mut blob = part.read_blob().expect("read");
    let parsed: ParsedPart = part::parse_part_blob(&blob).expect("parse");
    blob[parsed.footer_start + 9] ^= 0xff;
    part::write_part_bytes(&path, &blob).expect("write");
    drop(table);
    assert!(ColumnarTable::open(dir.path()).is_err());
}

#[test]
fn truncated_part_is_detected() {
    let dir = TempDir::new("truncated");
    let mut table = ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
    table.insert(&[vec![int(1)]]).expect("insert");
    table.flush().expect("flush");
    let path = table.parts()[0].path().to_path_buf();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open part")
        .set_len(0)
        .expect("truncate");
    drop(table);
    assert!(ColumnarTable::open(dir.path()).is_err());
}

#[test]
fn stats_reports_ratios() {
    let (_dir, mut sequential_table) = table(1, 1000);
    sequential_table
        .insert(&(0..1000).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    sequential_table.flush().expect("flush");
    let stats = &sequential_table.part_stats()[0];
    eprintln!(
        "am sequential: raw={} encoded={} ratio={:.2}",
        stats.total_raw_bytes, stats.total_encoded_bytes, stats.compression_ratio
    );
    assert_eq!(stats.columns.len(), 1);
    assert!(stats.total_raw_bytes > stats.total_encoded_bytes);
    assert!(stats.compression_ratio > 2.0, "{}", stats.compression_ratio);
    assert!(stats.columns[0].compression_ratio > 2.0);
    assert_eq!(
        stats.stored_bytes,
        sequential_table.parts()[0].stored_bytes()
    );

    let (_dir2, mut random_table) = table(1, 1000);
    let mut state = 123u64;
    let values: Vec<Row> = (0..1000)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            vec![int(state as i64)]
        })
        .collect();
    random_table.insert(&values).expect("insert");
    random_table.flush().expect("flush");
    let random_stats = &random_table.part_stats()[0];
    eprintln!(
        "am random:     raw={} encoded={} ratio={:.2}",
        random_stats.total_raw_bytes,
        random_stats.total_encoded_bytes,
        random_stats.compression_ratio
    );
    assert!(random_stats.compression_ratio < 1.5);
}

#[test]
fn wide_table_roundtrips() {
    let columns = 64;
    let (_dir, mut table) = table(columns, 7);
    let rows: Vec<Row> = (0..20)
        .map(|row| {
            (0..columns)
                .map(|column| int((row * columns + column) as i64))
                .collect()
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(all_rows(&table, columns), rows);
}

#[test]
fn compaction_of_empty_table_is_a_no_op() {
    let (_dir, mut table) = table(2, 4);
    let stats = table.compact().expect("compact");
    assert_eq!(stats.parts_before, 0);
    assert_eq!(stats.parts_after, 0);
    assert_eq!(stats.rows_after, 0);
    assert_eq!(table.part_count(), 0);
}

#[test]
fn batches_respect_batch_size() {
    let (_dir, mut table) = table(1, 100);
    table
        .insert(&(0..10).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    let (batches, _) = run_batches(&table, ScanRequest::all(1).with_batch_size(3));
    let lengths: Vec<usize> = batches.iter().map(|batch| batch.rows.len()).collect();
    assert_eq!(lengths, vec![3, 3, 3, 1]);
}

#[test]
fn analyze_reports_nulls_and_distinct_values() {
    let (_dir, mut table) = table(2, 2);
    table
        .insert(&[
            vec![int(1), Datum::Text("a".into())],
            vec![int(2), Datum::Null],
            vec![int(2), Datum::Text("b".into())],
            vec![Datum::Null, Datum::Text("a".into())],
        ])
        .expect("insert");
    table.flush().expect("flush");
    let stats = table.analyze().expect("analyze");
    assert_eq!(stats.row_count, 4);
    assert_eq!(stats.columns[0].null_count, 1);
    assert_eq!(stats.columns[0].distinct, 2);
    assert_eq!(stats.columns[0].min.as_deref(), Some("1"));
    assert_eq!(stats.columns[0].max.as_deref(), Some("2"));
    assert_eq!(stats.columns[1].null_count, 1);
    assert_eq!(stats.columns[1].distinct, 2);
    assert_eq!(stats.columns[1].min.as_deref(), Some("a"));
    assert_eq!(stats.columns[1].max.as_deref(), Some("b"));
}

#[test]
fn row_store_tombstones_are_not_visible() {
    let (_dir, mut table) = table(1, 100);
    let ids = table
        .insert(&[vec![int(10)], vec![int(20)]])
        .expect("insert");
    table.delete(&ids[..1]).expect("delete");
    assert_eq!(all_rows(&table, 1), vec![vec![int(20)]]);
}

#[test]
fn mixed_types_in_one_column_are_rejected() {
    let (_dir, mut table) = table(1, 100);
    table
        .insert(&[vec![int(1)], vec![Datum::Text("x".into())]])
        .expect("insert");
    assert!(table.flush().is_err());
    assert_eq!(table.part_count(), 0);
}

#[test]
fn row_width_mismatch_is_rejected() {
    let (_dir, mut table) = table(2, 4);
    assert!(table.insert(&[vec![int(1)]]).is_err());
}

#[test]
fn empty_projection_returns_empty_rows() {
    let (_dir, mut table) = table(2, 100);
    table
        .insert(&[vec![int(1), int(2)], vec![int(3), int(4)]])
        .expect("insert");
    let (rows, stats) = run_scan(&table, ScanRequest::project(&[]));
    assert_eq!(rows, vec![Vec::<Datum>::new(), Vec::<Datum>::new()]);
    assert_eq!(stats.rows_returned, 2);
}

#[test]
fn text_value_filter_works_after_flush() {
    let (_dir, mut table) = table(1, 3);
    table
        .insert(&[
            vec![Datum::Text("alpha".into())],
            vec![Datum::Text("beta".into())],
            vec![Datum::Text("alphabet".into())],
        ])
        .expect("insert");
    table.flush().expect("flush");
    let request = ScanRequest::all(1).with_value_filter(|_, value| match value {
        Datum::Text(text) => text.starts_with("alpha"),
        _ => true,
    });
    let (rows, stats) = run_scan(&table, request);
    assert_eq!(
        rows,
        vec![
            vec![Datum::Text("alpha".into())],
            vec![Datum::Text("alphabet".into())],
        ]
    );
    assert_eq!(stats.rows_filtered, 1);
}

#[test]
fn footer_roundtrip_and_checksum() {
    let mut delete_vector = DeleteVector::new(3);
    delete_vector.mark(1, 123);
    let footer = PartFooter {
        version: part::PART_VERSION,
        column_count: 1,
        total_rows: 3,
        vacuum_horizon: 0,
        codec: 0,
        key_id: 0,
        nonce: [0; 12],
        row_groups: vec![RowGroupDirectory {
            first_row: 0,
            row_count: 3,
            mvcc: None,
            chunks: vec![ChunkDescriptor {
                column: 0,
                kind: ColumnKind::Int8,
                recipe: Recipe::Delta,
                lz4: false,
                data_offset: 0,
                raw_len: 24,
                encoded_len: 5,
                stored_len: 5,
                null_count: 0,
                zone_map: ZoneMap {
                    min: Some(ZoneValue::Int(-1)),
                    max: Some(ZoneValue::Int(9)),
                },
                bloom: None,
                token_index: None,
            }],
        }],
        delete_vector,
        statistics: None,
    };
    let bytes = footer.serialize();
    let parsed = PartFooter::parse(&bytes).expect("parse footer");
    assert_eq!(parsed, footer);

    let blob = part::assemble_part(b"abcde", &footer);
    let parsed = part::parse_part_blob(&blob).expect("parse part");
    assert_eq!(parsed.footer, footer);
    let mut corrupted = blob.clone();
    corrupted[0] ^= 0xff;
    assert!(part::parse_part_blob(&corrupted).is_err());
}

#[test]
fn scan_stats_track_filtered_rows() {
    let (_dir, mut table) = table(1, 100);
    table
        .insert(&(0..5).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    let request = ScanRequest::all(1).with_value_filter(|_, value| match value {
        Datum::Int8(number) => *number % 2 == 0,
        _ => true,
    });
    let (rows, stats) = run_scan(&table, request);
    assert_eq!(rows, vec![vec![int(0)], vec![int(2)], vec![int(4)]]);
    assert_eq!(stats.rows_returned, 3);
    assert_eq!(stats.rows_filtered, 2);
}
