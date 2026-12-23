//! Recipe selection, encoded-domain pushdown and statistics through the AM.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    ColumnarTable, Predicate, Recipe, Row, ScanRequest, TableAm, TableOptions, part,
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
    let dir = TempDir::new("recipes");
    let options = TableOptions {
        target_rows,
        batch_size: 7,
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), columns, options).expect("create table");
    (dir, table)
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn scan_rows(table: &ColumnarTable, request: ScanRequest) -> Vec<Row> {
    let mut scan = table.scan(&request).expect("scan");
    let mut rows = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows.extend(batch.rows);
    }
    rows
}

fn recipe(table: &ColumnarTable, column: usize) -> Recipe {
    table.parts()[0].footer().row_groups[0].chunks[column].recipe
}

fn table_with_values(values: &[Datum], target_rows: usize) -> (TempDir, ColumnarTable) {
    let (dir, mut table) = table(1, target_rows);
    let rows: Vec<Row> = values.iter().map(|value| vec![value.clone()]).collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    (dir, table)
}

fn predicates() -> Vec<Predicate> {
    vec![
        Predicate::Eq(int(2)),
        Predicate::Lt(int(2)),
        Predicate::Le(int(2)),
        Predicate::Gt(int(2)),
        Predicate::Ge(int(2)),
        Predicate::IsNull,
        Predicate::IsNotNull,
        Predicate::Between(int(1), int(3)),
    ]
}

fn check_pushdown(table: &ColumnarTable, predicate: Predicate) {
    let pushed = scan_rows(
        table,
        ScanRequest::all(1).with_predicate(0, predicate.clone()),
    );
    let reference_predicate = predicate.clone();
    let reference = scan_rows(
        table,
        ScanRequest::all(1).with_value_filter(move |_, value| reference_predicate.matches(value)),
    );
    assert_eq!(pushed, reference, "predicate {predicate:?}");
}

#[test]
fn constant_values_choose_rle() {
    let (_dir, mut table) = table(1, 100);
    table.insert(&vec![vec![int(42)]; 100]).expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::Rle);
}

#[test]
fn sorted_values_choose_delta_family() {
    let (_dir, mut table) = table(1, 200);
    table
        .insert(&(0..200).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    assert!(matches!(
        recipe(&table, 0),
        Recipe::Delta | Recipe::DeltaOfDelta
    ));
}

#[test]
fn low_cardinality_chooses_dictionary() {
    let (_dir, mut table) = table(1, 1000);
    table
        .insert(
            &(0..1000)
                .map(|index| vec![int(1_000_000 * (index % 4 + 1))])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::Dictionary);
}

#[test]
fn random_values_choose_bitpack() {
    let (_dir, mut table) = table(1, 1000);
    let mut state = 0x1234_5678_9abc_def0u64;
    let rows: Vec<Row> = (0..1000)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            vec![int(state as i64)]
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::BitPack);
}

#[test]
fn float_series_choose_gorilla() {
    let (_dir, mut table) = table(1, 1000);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let rows: Vec<Row> = (0..1000)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let exponent = (state % 101) as i32;
            vec![Datum::Float8(2f64.powi(exponent))]
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::Gorilla);
}

#[test]
fn text_chooses_fsst() {
    let (_dir, mut table) = table(1, 100);
    let rows: Vec<Row> = (0..100)
        .map(|index| {
            vec![Datum::Text(format!(
                "the quick brown fox jumps over the lazy dog {index}"
            ))]
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::Fsst);
}

#[test]
fn bytea_chooses_lz4() {
    let (_dir, mut table) = table(1, 100);
    let rows: Vec<Row> = (0..100)
        .map(|index| vec![Datum::Bytea(vec![(index % 7) as u8; 200])])
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::Lz4);
}

#[test]
fn all_null_column_uses_varint_and_roundtrips() {
    let (_dir, mut table) = table(1, 10);
    table.insert(&vec![vec![Datum::Null]; 20]).expect("insert");
    table.flush().expect("flush");
    assert_eq!(recipe(&table, 0), Recipe::Varint);
    let rows = scan_rows(&table, ScanRequest::all(1));
    assert_eq!(rows, vec![vec![Datum::Null]; 20]);
}

#[test]
fn mixed_type_corpora_roundtrip_through_parts() {
    let (_dir, mut table) = table(4, 16);
    let rows: Vec<Row> = (0..50)
        .map(|index| {
            vec![
                int(index * 3 - 20),
                Datum::Float8(index as f64 * 0.5 - 3.0),
                Datum::Text(format!("row number {index}")),
                Datum::Bytea(vec![(index % 251) as u8; index as usize % 17]),
            ]
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    assert_eq!(scan_rows(&table, ScanRequest::all(4)), rows);
}

#[test]
fn pushdown_matches_reference_on_rle() {
    let (_dir, table) = table_with_values(&vec![int(2); 30], 30);
    assert_eq!(recipe(&table, 0), Recipe::Rle);
    for predicate in predicates() {
        check_pushdown(&table, predicate);
    }
}

#[test]
fn pushdown_matches_reference_on_dictionary() {
    let values: Vec<Datum> = (0..200)
        .map(|index| int(1_000_000 * (index % 4 + 1)))
        .collect();
    let (_dir, table) = table_with_values(&values, 200);
    assert_eq!(recipe(&table, 0), Recipe::Dictionary);
    for predicate in predicates() {
        check_pushdown(&table, predicate);
    }
}

#[test]
fn pushdown_matches_reference_on_for() {
    let values: Vec<Datum> = (0..64).map(|index| int(1_000_000 + index % 8)).collect();
    let (_dir, table) = table_with_values(&values, 64);
    assert_eq!(recipe(&table, 0), Recipe::FrameOfReference);
    for predicate in predicates() {
        check_pushdown(&table, predicate);
    }
}

#[test]
fn pushdown_matches_reference_on_bitpack_fallback() {
    let mut state = 99u64;
    let values: Vec<Datum> = (0..128)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            int(state as i64)
        })
        .collect();
    let (_dir, table) = table_with_values(&values, 64);
    assert_eq!(recipe(&table, 0), Recipe::BitPack);
    for predicate in predicates() {
        check_pushdown(&table, predicate);
    }
}

#[test]
fn pushdown_matches_reference_with_nulls() {
    let values: Vec<Datum> = (0..64)
        .map(|index| {
            if index % 3 == 0 {
                Datum::Null
            } else {
                int(index % 5)
            }
        })
        .collect();
    let (_dir, table) = table_with_values(&values, 16);
    for predicate in predicates() {
        check_pushdown(&table, predicate);
    }
}

#[test]
fn pushdown_matches_reference_on_row_store() {
    let (_dir, mut table) = table(1, 100);
    table
        .insert(
            &(0..20)
                .map(|index| {
                    vec![if index % 4 == 0 {
                        Datum::Null
                    } else {
                        int(index % 6)
                    }]
                })
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    for predicate in predicates() {
        check_pushdown(&table, predicate);
    }
}

#[test]
fn predicate_column_out_of_range_is_rejected() {
    let (_dir, table) = table(1, 4);
    let result = table.scan(&ScanRequest::all(1).with_predicate(5, Predicate::IsNull));
    assert!(result.is_err());
}

#[test]
fn stats_expose_recipes_and_ratios() {
    let (_dir, mut table) = table(2, 100);
    let rows: Vec<Row> = (0..100)
        .map(|index| vec![int(index), Datum::Text(format!("value {index}"))])
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    let stats = &table.part_stats()[0];
    assert_eq!(stats.columns.len(), 2);
    assert!(stats.columns[0].primary_recipe().is_some());
    assert!(!stats.columns[1].recipes.is_empty());
    assert!(stats.columns[0].ratio() > 1.0);
    assert!(stats.ratio() >= 1.0);
    assert_eq!(
        stats
            .columns
            .iter()
            .map(|column| column.stored_bytes)
            .sum::<u64>(),
        stats.stored_bytes
    );
    assert!(stats.total_encoded_bytes >= stats.total_compressed_bytes);
}

#[test]
fn corrupt_recipe_tag_is_rejected_on_open() {
    let dir = TempDir::new("corrupt_recipe");
    let mut table = ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
    table.insert(&[vec![int(1)], vec![int(2)]]).expect("insert");
    table.flush().expect("flush");
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let mut blob = part.read_blob().expect("read");
    let parsed = part::parse_part_blob(&blob).expect("parse");
    let recipe_offset = parsed.footer_start + 8 + 4 + 4 + 8 + 4 + 4 + 8 + 8 + 4 + 4 + 1;
    blob[recipe_offset] = 99;
    part::write_part_bytes(&path, &blob).expect("write");
    drop(table);
    assert!(ColumnarTable::open(dir.path()).is_err());
}

#[test]
fn lz4_flag_is_false_when_the_block_does_not_shrink() {
    let (_dir, mut table) = table(1, 1000);
    let mut state = 7u64;
    let rows: Vec<Row> = (0..1000)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            vec![int(state as i64)]
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    let chunk = &table.parts()[0].footer().row_groups[0].chunks[0];
    assert!(!chunk.lz4);
    assert_eq!(chunk.stored_len, chunk.encoded_len);
}

#[test]
fn empty_table_with_predicate_scans_nothing() {
    let (_dir, table) = table(1, 4);
    let rows = scan_rows(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::IsNotNull),
    );
    assert!(rows.is_empty());
}
