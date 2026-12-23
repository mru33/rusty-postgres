//! Index bridge, statistics view, compression policy and verification tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    ColumnarTable, CompressionPolicy, IndexBridge, Part, Row, ScanRequest, StableRowId, StatsView,
    TableAm, TableOptions, part,
};
use rusty_mvcc::{Clog, CommandId, Snapshot, TransactionId};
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
            "rusty_columnar_isp_{prefix}_{}_{sequence}_{nanos}",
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
        batch_size: 8,
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), columns, options).expect("create table");
    (dir, table)
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn all_rows(table: &ColumnarTable, columns: usize) -> Vec<Row> {
    let mut scan = table.scan(&ScanRequest::all(columns)).expect("scan");
    let mut rows = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows.extend(batch.rows);
    }
    rows
}

fn snapshot() -> Snapshot {
    Snapshot::new(
        TransactionId::FIRST_NORMAL,
        TransactionId::from_u32(100),
        vec![],
        CommandId::from_u32(1),
    )
}

#[test]
fn index_bridge_resolves_visible_rows() {
    let (_dir, mut table) = table(1, 16);
    table
        .insert(&[vec![int(10)], vec![int(20)], vec![int(30)]])
        .expect("insert");
    table.flush().expect("flush");
    let mut scan = table.scan(&ScanRequest::all(1)).expect("scan");
    let mut ids = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        ids.extend(batch.row_ids);
    }
    drop(scan);
    table.delete(&ids[..1]).expect("delete");

    let clog = Clog::in_memory();
    let snapshot = snapshot();
    let map = table.row_id_map();
    let bridge = IndexBridge::new(&table, map);
    let stable: Vec<StableRowId> = map.entries().map(|(stable, _)| stable).collect();
    assert_eq!(stable.len(), 3);
    let tids: Vec<_> = stable
        .iter()
        .map(|stable| IndexBridge::tid(*stable))
        .collect();
    let visible = bridge
        .resolve(&tids, &snapshot, &clog, TransactionId::INVALID)
        .expect("resolve");
    assert_eq!(visible, stable[1..].to_vec());
    assert_eq!(bridge.resolve_tid(tids[0]), Some(ids[0]));
}

#[test]
fn stable_row_ids_survive_flush_compaction_and_reopen() {
    let dir = TempDir::new("stable");
    let options = TableOptions::default();
    let mut table = ColumnarTable::create(dir.path(), 1, options).expect("create");
    table
        .insert(&[vec![int(1)], vec![int(2)], vec![int(3)]])
        .expect("insert");
    let stable: Vec<StableRowId> = table
        .row_id_map()
        .entries()
        .map(|(stable, _)| stable)
        .collect();
    table.flush().expect("flush");
    for id in &stable {
        assert!(table.row_id_map().get(*id).is_some());
    }
    table.compact().expect("compact");
    for id in &stable {
        assert!(table.row_id_map().get(*id).is_some());
    }
    drop(table);
    let table = ColumnarTable::open(dir.path()).expect("open");
    for id in &stable {
        assert!(table.row_id_map().get(*id).is_some());
    }
}

#[test]
fn stats_view_matches_bruteforce() {
    let (_dir, mut table) = table(2, 100);
    let rows: Vec<Row> = (0..4)
        .map(|index| vec![int(index), Datum::Text("x".repeat(index as usize + 1))])
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    let stats = &table.part_stats()[0];
    let view = StatsView::from_table(&table);
    assert_eq!(view.parts.len(), 1);
    let row = &view.parts[0];
    assert_eq!(row.part, table.parts()[0].id());
    assert_eq!(row.rows, 4);
    assert_eq!(row.raw_bytes, 4 * 8 + (1 + 2 + 3 + 4));
    assert_eq!(row.encoded_bytes, stats.total_encoded_bytes);
    assert_eq!(row.stored_bytes, stats.stored_bytes);
    assert!((row.compression_ratio - stats.ratio()).abs() < f64::EPSILON);
    assert!(row.recipes.iter().any(|recipe| recipe.starts_with("0:")));
    assert!(row.recipes.iter().any(|recipe| recipe == "1:fsst"));
    assert_eq!(row.zone_map_effectiveness, 1.0);
    assert_eq!(row.delete_vector_bytes, stats.delete_vector_bytes);
    assert_eq!(row.mvcc_bytes, stats.mvcc_stored_bytes);
    let rendered = view.render();
    assert!(rendered.contains(&row.part.to_string()));
    assert!(rendered.contains("compression_ratio"));
}

#[test]
fn compression_policy_none_forbids_lz4() {
    let dir = TempDir::new("none");
    let options = TableOptions {
        compression: CompressionPolicy::None,
        ..TableOptions::default()
    };
    let mut table = ColumnarTable::create(dir.path(), 1, options).expect("create");
    table
        .insert(&(0..200).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let chunk = &table.parts()[0].footer().row_groups[0].chunks[0];
    assert!(!chunk.lz4);
}

#[test]
fn compression_policy_lz4_forces_the_stage() {
    let dir = TempDir::new("lz4");
    let options = TableOptions {
        compression: CompressionPolicy::Lz4,
        min_compression_gain: 0.99,
        ..TableOptions::default()
    };
    let mut table = ColumnarTable::create(dir.path(), 1, options).expect("create");
    table
        .insert(&(0..200).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let chunk = &table.parts()[0].footer().row_groups[0].chunks[0];
    assert!(chunk.lz4);
    assert!(chunk.stored_len < chunk.encoded_len);
}

#[test]
fn automatic_policy_honours_the_minimum_gain() {
    let dir = TempDir::new("auto");
    let options = TableOptions {
        min_compression_gain: 0.99,
        ..TableOptions::default()
    };
    let mut table = ColumnarTable::create(dir.path(), 1, options).expect("create");
    table
        .insert(&(0..200).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    assert!(!table.parts()[0].footer().row_groups[0].chunks[0].lz4);

    table
        .reencode(CompressionPolicy::Auto, 0.0)
        .expect("reencode");
    assert!(table.parts()[0].footer().row_groups[0].chunks[0].lz4);
}

#[test]
fn reencode_preserves_rows_and_changes_policy() {
    let (_dir, mut table) = table(1, 1000);
    table
        .insert(&(0..200).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let before = all_rows(&table, 1);
    let stats = table
        .reencode(CompressionPolicy::None, 0.0)
        .expect("reencode");
    assert_eq!(stats.rows_after, 200);
    assert!(!table.parts()[0].footer().row_groups[0].chunks[0].lz4);
    assert_eq!(all_rows(&table, 1), before);
    table
        .reencode(CompressionPolicy::Lz4, 0.0)
        .expect("reencode");
    assert!(table.parts()[0].footer().row_groups[0].chunks[0].lz4);
    assert_eq!(all_rows(&table, 1), before);
}

#[test]
fn verify_accepts_a_valid_part() {
    let (_dir, mut table) = table(1, 16);
    table
        .insert(&(0..10).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    table.parts()[0].verify().expect("valid part");
}

#[test]
fn verify_rejects_corrupted_footer() {
    let (_dir, mut table) = table(1, 16);
    table
        .insert(&(0..10).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let mut blob = part.read_blob().expect("read");
    let parsed = part::parse_part_blob(&blob).expect("parse");
    blob[parsed.footer_start + 9] ^= 0xff;
    part::write_part_bytes(&path, &blob).expect("write");
    assert!(Part::open(part.id(), &path).is_err());
}

#[test]
fn verify_rejects_corrupted_mvcc_metadata() {
    let (_dir, mut table) = table(1, 16);
    table
        .insert(&(0..10).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let blob = part.read_blob().expect("read");
    let mut parsed = part::parse_part_blob(&blob).expect("parse");
    let data = blob[..parsed.data_len].to_vec();
    let mvcc = parsed.footer.row_groups[0].mvcc.as_mut().expect("mvcc");
    mvcc.xmin.stored_len -= 1;
    mvcc.xmin.encoded_len -= 1;
    let updated = part::assemble_part(&data, &parsed.footer);
    part::write_part_bytes(&path, &updated).expect("write");
    let reopened = Part::open(part.id(), &path).expect("open");
    assert!(reopened.verify().is_err());
}
