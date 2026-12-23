//! Streaming merge, part encryption and bulk-writer coverage.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    AeadCodec, BulkWriter, ColumnarTable, Part, PartMerge, PartMergeWriter, Row, ScanRequest,
    SortKey, TableAm, TableOptions, part,
};
use rusty_mvcc::{CommandId, TransactionId};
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
            "rusty_columnar_mcb_{prefix}_{}_{sequence}_{nanos}",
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

fn table(columns: usize, target_rows: usize, sorted_by: Vec<SortKey>) -> (TempDir, ColumnarTable) {
    let dir = TempDir::new("table");
    let options = TableOptions {
        target_rows,
        batch_size: 8,
        sorted_by,
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), columns, options).expect("create table");
    (dir, table)
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn scan_rows(table: &ColumnarTable, columns: usize) -> Vec<Row> {
    let mut scan = table.scan(&ScanRequest::all(columns)).expect("scan");
    let mut rows = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows.extend(batch.rows);
    }
    rows
}

fn int_values(rows: &[Row]) -> Vec<i64> {
    rows.iter()
        .map(|row| match row[0] {
            Datum::Int8(value) => value,
            _ => panic!("unexpected datum"),
        })
        .collect()
}

#[test]
fn part_merge_orders_overlapping_parts() {
    let (_dir, mut table) = table(1, 4, vec![SortKey::asc(0)]);
    table
        .insert(
            &[0, 2, 4, 6]
                .into_iter()
                .map(|value| vec![int(value)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    table
        .insert(
            &[1, 3, 5, 7]
                .into_iter()
                .map(|value| vec![int(value)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    assert_eq!(table.part_count(), 2);
    let keys = [SortKey::asc(0)];
    let mut merge = PartMerge::open(table.parts(), &keys, table.row_id_map()).expect("merge");
    let mut values = Vec::new();
    let mut maximum_heap = 0;
    while let Some((_, version)) = merge.next_entry().expect("entry") {
        maximum_heap = maximum_heap.max(merge.heap_len());
        assert!(merge.heap_len() <= table.parts().len());
        values.push(match version.row[0] {
            Datum::Int8(value) => value,
            _ => panic!("unexpected"),
        });
    }
    assert_eq!(values, (0..8).collect::<Vec<_>>());
    assert!(maximum_heap <= 2);
    assert_eq!(merge.yielded(), 8);
}

#[test]
fn part_merge_of_no_parts_is_empty() {
    let (_dir, table) = table(1, 4, vec![SortKey::asc(0)]);
    let keys = [SortKey::asc(0)];
    let mut merge = PartMerge::open(table.parts(), &keys, table.row_id_map()).expect("merge");
    assert!(merge.next_entry().expect("entry").is_none());
}

#[test]
fn part_merge_writer_emits_merged_parts() {
    let (_source_dir, mut source) = table(1, 4, vec![SortKey::asc(0)]);
    source
        .insert(
            &[0, 2, 4, 6]
                .into_iter()
                .map(|value| vec![int(value)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    source.flush().expect("flush");
    source
        .insert(
            &[1, 3, 5, 7]
                .into_iter()
                .map(|value| vec![int(value)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    source.flush().expect("flush");

    let (_dest_dir, mut destination) = table(1, 3, vec![SortKey::asc(0)]);
    let keys = [SortKey::asc(0)];
    let mut merge = PartMerge::open(source.parts(), &keys, source.row_id_map()).expect("merge");
    let stats = {
        let mut writer = PartMergeWriter::new(&mut destination);
        writer.write(&mut merge).expect("write")
    };
    assert_eq!(stats.rows_merged, 8);
    assert_eq!(stats.parts_written, 3);
    assert_eq!(
        int_values(&scan_rows(&destination, 1)),
        (0..8).collect::<Vec<_>>()
    );
}

#[test]
fn bulk_writer_covers_all_supported_datum_kinds() {
    let (_bulk_dir, mut bulk) = table(10, 16, Vec::new());
    let (_row_dir, mut rows_table) = table(10, 16, Vec::new());
    let rows: Vec<Row> = (0..40)
        .map(|index| {
            vec![
                Datum::Bool(index % 2 == 0),
                Datum::Int2(index as i16),
                if index % 7 == 0 {
                    Datum::Null
                } else {
                    Datum::Int4(index)
                },
                Datum::Int8(i64::from(index) * 3),
                Datum::Float4(index as f32 + 0.5),
                Datum::Float8(index as f64 * 0.25),
                Datum::Text(format!("text {index}")),
                Datum::Json(format!("{{\"i\":{index}}}")),
                Datum::Jsonb(format!("[{index}]")),
                Datum::Bytea(vec![index as u8; index as usize % 5]),
            ]
        })
        .collect();
    {
        let mut writer = BulkWriter::new(&mut bulk, TransactionId::from_u32(10), CommandId::FIRST);
        writer.append_many(&rows).expect("append");
        let stats = writer.finish().expect("finish");
        assert_eq!(stats.rows_written, 40);
    }
    rows_table.insert(&rows).expect("insert");
    rows_table.flush().expect("flush");
    assert_eq!(scan_rows(&bulk, 10), scan_rows(&rows_table, 10));
}

fn encrypted_table() -> (TempDir, ColumnarTable, Arc<AeadCodec>) {
    let dir = TempDir::new("encrypted");
    let mut table = ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
    let codec = Arc::new(AeadCodec::new(7, &[3u8; 32]).expect("codec"));
    table.set_part_codec(codec.clone());
    table
        .insert(&(0..20).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    (dir, table, codec)
}

#[test]
fn encrypted_part_roundtrips_and_reopens() {
    let (dir, table, codec) = encrypted_table();
    let footer = table.parts()[0].footer();
    assert_eq!(footer.codec, 1);
    assert_eq!(footer.key_id, 7);
    assert_eq!(
        int_values(&scan_rows(&table, 1)),
        (0..20).collect::<Vec<_>>()
    );
    table.parts()[0].verify().expect("verify");
    drop(table);
    let table = ColumnarTable::open_with_codec(dir.path(), codec).expect("open");
    assert_eq!(
        int_values(&scan_rows(&table, 1)),
        (0..20).collect::<Vec<_>>()
    );
}

#[test]
fn encrypted_part_tampering_is_detected() {
    let (_dir, table, codec) = encrypted_table();
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let mut raw = part::read_part_bytes(&path).expect("read");
    let tag_start = raw.len() - 28;
    raw[tag_start] ^= 0xff;
    part::write_part_bytes(&path, &raw).expect("write");
    let reopened = Part::open_with_codec(part.id(), &path, codec).expect("open");
    assert!(reopened.read_blob().is_err());
}

#[test]
fn encrypted_part_wrong_key_is_rejected() {
    let (_dir, table, _codec) = encrypted_table();
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let same_id = Arc::new(AeadCodec::new(7, &[4u8; 32]).expect("codec"));
    let opened = Part::open_with_codec(part.id(), &path, same_id).expect("key id matches");
    assert!(opened.read_blob().is_err());
    let other_id = Arc::new(AeadCodec::new(8, &[3u8; 32]).expect("codec"));
    assert!(Part::open_with_codec(part.id(), &path, other_id).is_err());
}

#[test]
fn unencrypted_part_has_zero_codec_metadata() {
    let (_dir, mut table) = table(1, 4, Vec::new());
    table.insert(&[vec![int(1)]]).expect("insert");
    table.flush().expect("flush");
    let footer = table.parts()[0].footer();
    assert_eq!(footer.codec, 0);
    assert_eq!(footer.key_id, 0);
    assert_eq!(footer.nonce, [0; 12]);
}
