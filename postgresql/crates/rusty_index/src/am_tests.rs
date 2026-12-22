//! Cross-access-method tests for the hash and BRIN indexes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::{BTreeIndex, BrinIndex, HashIndex, IndexAm, IndexError, IndexKind, MAX_KEY_SIZE, Tid};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let number = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusty_index_am_{tag}_{}_{number}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

fn key(number: u32) -> Vec<u8> {
    number.to_be_bytes().to_vec()
}

fn new_hash(tag: &str, unique: bool) -> (TempDir, HashIndex) {
    let dir = TempDir::new(tag);
    let index = HashIndex::create(dir.join("hash"), unique).unwrap();
    (dir, index)
}

fn new_brin(tag: &str, pages_per_range: u32) -> (TempDir, BrinIndex) {
    let dir = TempDir::new(tag);
    let index = BrinIndex::create_with_pages_per_range(dir.join("brin"), pages_per_range).unwrap();
    (dir, index)
}

fn oracle_insert(oracle: &mut HashMap<Vec<u8>, Vec<Tid>>, key: &[u8], tid: Tid) -> bool {
    let entries = oracle.entry(key.to_vec()).or_default();
    if entries.contains(&tid) {
        false
    } else {
        entries.push(tid);
        entries.sort_unstable();
        true
    }
}

fn oracle_delete(oracle: &mut HashMap<Vec<u8>, Vec<Tid>>, key: &[u8], tid: Tid) -> bool {
    let Some(entries) = oracle.get_mut(key) else {
        return false;
    };
    let Some(position) = entries.iter().position(|entry| *entry == tid) else {
        return false;
    };
    entries.remove(position);
    if entries.is_empty() {
        oracle.remove(key);
    }
    true
}

#[test]
fn btree_implements_the_shared_trait() {
    let dir = TempDir::new("am_btree");
    let mut index: BTreeIndex = BTreeIndex::create(dir.join("btree"), false).unwrap();
    assert_eq!(index.kind(), IndexKind::BTree);
    IndexAm::insert(&mut index, b"a", Tid::new(1)).unwrap();
    assert_eq!(
        IndexAm::search(&mut index, b"a").unwrap(),
        vec![Tid::new(1)]
    );
    assert!(IndexAm::delete(&mut index, b"a", Tid::new(1)).unwrap());
    IndexAm::check(&mut index).unwrap();
}

#[test]
fn hash_implements_the_shared_trait() {
    let (_dir, mut index) = new_hash("am_hash", true);
    assert_eq!(index.kind(), IndexKind::Hash);
    IndexAm::insert(&mut index, b"a", Tid::new(1)).unwrap();
    assert!(!IndexAm::insert(&mut index, b"a", Tid::new(2)).unwrap());
    assert_eq!(
        IndexAm::search(&mut index, b"a").unwrap(),
        vec![Tid::new(1)]
    );
    assert!(IndexAm::delete(&mut index, b"a", Tid::new(1)).unwrap());
    IndexAm::check(&mut index).unwrap();
}

#[test]
fn brin_implements_the_shared_trait() {
    let (_dir, mut index) = new_brin("am_brin", 8);
    assert_eq!(index.kind(), IndexKind::Brin);
    IndexAm::insert(&mut index, &key(10), BrinIndex::make_tid(10, 1)).unwrap();
    let found = IndexAm::search(&mut index, &key(10)).unwrap();
    assert_eq!(found, vec![Tid::new(8)]);
    assert!(matches!(
        IndexAm::delete(&mut index, &key(10), Tid::new(1)),
        Err(IndexError::Unsupported(_))
    ));
    IndexAm::check(&mut index).unwrap();
}

#[test]
fn hash_insert_and_search() {
    let (_dir, mut index) = new_hash("hash_basic", false);
    assert!(index.insert(b"alpha", Tid::new(3)).unwrap());
    assert!(index.insert(b"beta", Tid::new(4)).unwrap());
    assert_eq!(index.search(b"alpha").unwrap(), vec![Tid::new(3)]);
    assert_eq!(index.search(b"beta").unwrap(), vec![Tid::new(4)]);
    assert_eq!(index.search(b"gamma").unwrap(), Vec::new());
    assert_eq!(index.len(), 2);
    index.check().unwrap();
}

#[test]
fn hash_unique_index_rejects_a_second_key() {
    let (_dir, mut index) = new_hash("hash_unique", true);
    assert!(index.insert(b"k", Tid::new(1)).unwrap());
    assert!(!index.insert(b"k", Tid::new(2)).unwrap());
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(1)]);
    assert_eq!(index.len(), 1);
    index.check().unwrap();
}

#[test]
fn hash_non_unique_index_keeps_every_tid_sorted() {
    let (_dir, mut index) = new_hash("hash_multi", false);
    for tid in [9, 2, 5, 2] {
        index.insert(b"k", Tid::new(tid)).unwrap();
    }
    assert_eq!(
        index.search(b"k").unwrap(),
        vec![Tid::new(2), Tid::new(5), Tid::new(9)]
    );
    index.check().unwrap();
}

#[test]
fn hash_delete_removes_one_entry() {
    let (_dir, mut index) = new_hash("hash_delete", false);
    index.insert(b"k", Tid::new(1)).unwrap();
    index.insert(b"k", Tid::new(2)).unwrap();
    assert!(!index.delete(b"k", Tid::new(9)).unwrap());
    assert!(index.delete(b"k", Tid::new(1)).unwrap());
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(2)]);
    assert_eq!(index.len(), 1);
    index.check().unwrap();
}

#[test]
fn hash_persists_across_reopen() {
    let dir = TempDir::new("hash_persist");
    let path = dir.join("hash");
    {
        let mut index = HashIndex::create(&path, true).unwrap();
        for number in 0..200u32 {
            index
                .insert(&key(number), Tid::new(u64::from(number)))
                .unwrap();
        }
        index.check().unwrap();
    }
    let mut index = HashIndex::open(&path).unwrap();
    assert!(index.is_unique());
    for number in 0..200u32 {
        assert_eq!(
            index.search(&key(number)).unwrap(),
            vec![Tid::new(u64::from(number))]
        );
    }
    index.check().unwrap();
}

#[test]
fn hash_splits_grow_the_bucket_count() {
    let (_dir, mut index) = new_hash("hash_split", true);
    let (initial_high, initial_low) = index.masks();
    assert_eq!(initial_high, 1);
    assert_eq!(initial_low, 0);
    assert_eq!(index.bucket_count(), 2);
    for number in 0..2000u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    assert!(index.bucket_count() > 2);
    assert!(index.bucket_count() > initial_high + 1);
    let (high, low) = index.masks();
    assert!(high >= initial_high);
    assert_eq!(low, high >> 1);
    for number in 0..2000u32 {
        assert_eq!(
            index.search(&key(number)).unwrap(),
            vec![Tid::new(u64::from(number))]
        );
    }
    index.check().unwrap();
}

#[test]
fn hash_large_keys_use_overflow_pages() {
    let (_dir, mut index) = new_hash("hash_overflow", false);
    let big = vec![0xAB; MAX_KEY_SIZE];
    for tid in 0..20u64 {
        index.insert(&big, Tid::new(tid)).unwrap();
    }
    let found = index.search(&big).unwrap();
    assert_eq!(found.len(), 20);
    index.check().unwrap();
}

#[test]
fn hash_deleting_everything_leaves_a_valid_empty_index() {
    let (_dir, mut index) = new_hash("hash_delete_all", false);
    for number in 0..300u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    for number in 0..300u32 {
        assert!(
            index
                .delete(&key(number), Tid::new(u64::from(number)))
                .unwrap()
        );
    }
    assert!(index.is_empty());
    assert_eq!(index.len(), 0);
    index.check().unwrap();
}

#[test]
fn hash_property_random_operations_match_hashmap() {
    let (_dir, mut index) = new_hash("hash_prop", false);
    let mut oracle: HashMap<Vec<u8>, Vec<Tid>> = HashMap::new();
    let mut rng = Rng::new(0x1234_5678_9ABC_DEF0);
    for step in 0..5000 {
        let key = self::key(rng.below(200) as u32);
        let tid = Tid::new(rng.below(6));
        if rng.below(3) == 0 {
            let expected = oracle_delete(&mut oracle, &key, tid);
            assert_eq!(
                index.delete(&key, tid).unwrap(),
                expected,
                "delete at step {step}"
            );
        } else {
            let expected = oracle_insert(&mut oracle, &key, tid);
            assert_eq!(
                index.insert(&key, tid).unwrap(),
                expected,
                "insert at step {step}"
            );
        }
        if step % 1000 == 0 {
            index.check().unwrap();
        }
    }
    for number in 0..210u32 {
        let key = self::key(number);
        let expected = oracle.get(&key).cloned().unwrap_or_default();
        assert_eq!(index.search(&key).unwrap(), expected);
    }
    let expected_total: usize = oracle.values().map(Vec::len).sum();
    assert_eq!(index.len(), expected_total as u64);
    index.check().unwrap();
}

#[test]
fn hash_property_unique_mode_matches_hashmap() {
    let (_dir, mut index) = new_hash("hash_prop_unique", true);
    let mut oracle: HashMap<Vec<u8>, Tid> = HashMap::new();
    let mut rng = Rng::new(0xC0FF_EE00_1234_5678);
    for step in 0..2000 {
        let key = key(rng.below(80) as u32);
        let tid = Tid::new(rng.below(10));
        if rng.below(4) == 0 {
            let expected = oracle.remove(&key).is_some();
            assert_eq!(
                index.delete(&key, tid).unwrap(),
                expected,
                "delete at step {step}"
            );
        } else {
            let expected = !oracle.contains_key(&key);
            assert_eq!(
                index.insert(&key, tid).unwrap(),
                expected,
                "insert at step {step}"
            );
            oracle.entry(key).or_insert(tid);
        }
    }
    for number in 0..90u32 {
        let key = self::key(number);
        let expected: Vec<Tid> = oracle.get(&key).copied().into_iter().collect();
        assert_eq!(index.search(&key).unwrap(), expected);
    }
    index.check().unwrap();
}

#[test]
fn hash_check_detects_a_corrupted_page_header() {
    let (_dir, mut index) = new_hash("hash_bad_header", false);
    for number in 0..20u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let block = index.primary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn hash_check_detects_a_cycle() {
    let (_dir, mut index) = new_hash("hash_cycle", false);
    for number in 0..20u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let block = index.primary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 12..special + 16].copy_from_slice(&block.to_le_bytes());
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn hash_check_detects_a_checksum_mismatch() {
    let (_dir, mut index) = new_hash("hash_checksum", false);
    for number in 0..20u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let block = index.primary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    page.as_bytes_mut()[120] ^= 0xFF;
    index.store.file.write_block(block, &page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn brin_empty_index() {
    let (_dir, mut index) = new_brin("brin_empty", 8);
    assert!(index.is_empty());
    assert_eq!(index.range_count(), 0);
    assert!(index.summary(0).unwrap().is_empty());
    let scan = index.range_scan(b"a", b"z").unwrap();
    assert!(scan.is_empty());
    index.check().unwrap();
}

#[test]
fn brin_monotonic_data_gives_tight_summaries() {
    let (_dir, mut index) = new_brin("brin_monotonic", 128);
    let entries: Vec<(u32, Option<Vec<u8>>)> = (0..1000u32)
        .map(|block| (block, Some(key(block))))
        .collect();
    index.summarize(&entries).unwrap();
    assert_eq!(index.range_count(), 8);
    for range in 0..index.range_count() {
        let summary = index.summary(range).unwrap();
        if summary.value_count() == 0 {
            continue;
        }
        let min = u32::from_be_bytes(summary.min().unwrap().try_into().unwrap());
        let max = u32::from_be_bytes(summary.max().unwrap().try_into().unwrap());
        assert!(max - min <= 127, "range {range} spans {min}..={max}");
    }
    index.check().unwrap();
}

#[test]
fn brin_random_data_gives_wide_ranges() {
    let (_dir, mut index) = new_brin("brin_random", 128);
    let mut rng = Rng::new(0xDEAD_BEEF_0BAD_F00D);
    let mut entries: Vec<(u32, Option<Vec<u8>>)> = (0..2000u32)
        .map(|block| (block, Some(key(rng.next() as u32))))
        .collect();
    entries.sort_by_key(|entry| entry.0);
    index.summarize(&entries).unwrap();
    let mut widest = 0u32;
    for range in 0..index.range_count() {
        let summary = index.summary(range).unwrap();
        if summary.value_count() == 0 {
            continue;
        }
        let min = u32::from_be_bytes(summary.min().unwrap().try_into().unwrap());
        let max = u32::from_be_bytes(summary.max().unwrap().try_into().unwrap());
        widest = widest.max(max - min);
    }
    assert!(widest > 1_000_000, "widest range was only {widest}");
    index.check().unwrap();
}

#[test]
fn brin_range_scan_returns_candidates_and_rechecks() {
    let (_dir, mut index) = new_brin("brin_scan", 8);
    for block in 0..100u32 {
        index.insert_value(block, &key(block)).unwrap();
    }
    let scan = index.range_scan(&key(20), &key(40)).unwrap();
    assert!(!scan.is_empty());
    for range in scan.ranges() {
        assert!(range.start_block <= 40 && range.end_block >= 20);
        assert!(range.block_count() <= 8);
    }
    assert!(scan.recheck().matches(&key(30)));
    assert!(!scan.recheck().matches(&key(10)));
    assert!(!scan.recheck().matches(&key(50)));
    index.check().unwrap();
}

#[test]
fn brin_counts_nulls_per_range() {
    let (_dir, mut index) = new_brin("brin_nulls", 8);
    index.insert_value(0, &key(1)).unwrap();
    index.insert_null(0).unwrap();
    index.insert_null(0).unwrap();
    index.insert_value(9, &key(2)).unwrap();
    let first = index.summary(0).unwrap();
    assert_eq!(first.value_count(), 1);
    assert_eq!(first.null_count(), 2);
    let second = index.summary(1).unwrap();
    assert_eq!(second.value_count(), 1);
    assert_eq!(second.null_count(), 0);
    index.check().unwrap();
}

#[test]
fn brin_summarize_matches_incremental_inserts() {
    let entries: Vec<(u32, Option<Vec<u8>>)> = (0..400u32)
        .map(|block| {
            if block % 7 == 0 {
                (block, None)
            } else {
                (block, Some(key(block * 3)))
            }
        })
        .collect();
    let (_sum_dir, mut summarized) = new_brin("brin_summarized", 16);
    summarized.summarize(&entries).unwrap();
    let (_inc_dir, mut incremental) = new_brin("brin_incremental", 16);
    for (block, value) in &entries {
        match value {
            Some(value) => {
                incremental.insert_value(*block, value).unwrap();
            }
            None => {
                incremental.insert_null(*block).unwrap();
            }
        }
    }
    assert_eq!(summarized.range_count(), incremental.range_count());
    assert_eq!(summarized.len(), incremental.len());
    for range in 0..summarized.range_count() {
        assert_eq!(
            summarized.summary(range).unwrap(),
            incremental.summary(range).unwrap()
        );
    }
    summarized.check().unwrap();
    incremental.check().unwrap();
}

#[test]
fn brin_persists_across_reopen() {
    let dir = TempDir::new("brin_persist");
    let path = dir.join("brin");
    {
        let mut index = BrinIndex::create_with_pages_per_range(&path, 8).unwrap();
        for block in 0..100u32 {
            index.insert_value(block, &key(block)).unwrap();
        }
        index.check().unwrap();
    }
    let mut index = BrinIndex::open(&path).unwrap();
    assert_eq!(index.pages_per_range(), 8);
    assert_eq!(index.len(), 100);
    let scan = index.range_scan(&key(20), &key(25)).unwrap();
    assert!(!scan.is_empty());
    index.check().unwrap();
}

#[test]
fn brin_check_detects_a_corrupted_summary() {
    let (_dir, mut index) = new_brin("brin_bad_summary", 8);
    for block in 0..20u32 {
        index.insert_value(block, &key(block)).unwrap();
    }
    let block = index.summary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    let offset = usize::from(page.item_id(0).unwrap().offset());
    page.as_bytes_mut()[offset] = 2;
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn brin_check_detects_a_mislabelled_summary() {
    let (_dir, mut index) = new_brin("brin_bad_label", 8);
    for block in 0..20u32 {
        index.insert_value(block, &key(block)).unwrap();
    }
    let block = index.summary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 8..special + 12].copy_from_slice(&7u32.to_le_bytes());
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn brin_rejects_unsorted_summarize_input() {
    let (_dir, mut index) = new_brin("brin_unsorted", 8);
    let entries = vec![(10u32, Some(key(10))), (2u32, Some(key(2)))];
    assert!(matches!(
        index.summarize(&entries),
        Err(IndexError::Corrupt(_))
    ));
}
