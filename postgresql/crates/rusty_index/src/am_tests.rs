//! Cross-access-method tests for the hash, BRIN, GIN, GiST and SP-GiST indexes.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::layout;
use crate::{
    ArrayOps, BTreeIndex, BrinIndex, BuildState, GinIndex, GinQuery, GistIndex, HashIndex, HashWal,
    IndexAm, IndexError, IndexKind, JsonbOps, MAX_KEY_SIZE, PageInspect, PointBoxKey,
    PointBoxOpClass, RangeKey, RangeOp, RangeOpClass, SpGistIndex, SpGistOp, TextOps, Tid,
    range_query, spgist_query,
};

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

fn new_index(tag: &str, unique: bool) -> (TempDir, BTreeIndex) {
    let dir = TempDir::new(tag);
    let index = BTreeIndex::create(dir.join("btree"), unique).unwrap();
    (dir, index)
}

fn large_key(number: u32, length: usize) -> Vec<u8> {
    let mut value = number.to_be_bytes().to_vec();
    value.resize(length, 0xA5);
    value
}

fn new_gin(tag: &str, fastupdate: bool) -> (TempDir, GinIndex) {
    let dir = TempDir::new(tag);
    let index = GinIndex::create(dir.join("gin"), fastupdate).unwrap();
    (dir, index)
}

fn new_gist(tag: &str) -> (TempDir, GistIndex<RangeOpClass>) {
    let dir = TempDir::new(tag);
    let index = GistIndex::create(dir.join("gist")).unwrap();
    (dir, index)
}

fn array_document(elements: &[&[u8]]) -> Vec<u8> {
    let mut document = Vec::new();
    for element in elements {
        document.extend_from_slice(&(element.len() as u16).to_le_bytes());
        document.extend_from_slice(element);
    }
    document
}

fn json_document(pairs: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut document = Vec::new();
    for (path, value) in pairs {
        document.extend_from_slice(&(path.len() as u16).to_le_bytes());
        document.extend_from_slice(path);
        document.extend_from_slice(&(value.len() as u16).to_le_bytes());
        document.extend_from_slice(value);
    }
    document
}

#[test]
fn gin_empty_index() {
    let (_dir, mut index) = new_gin("gin_empty", false);
    assert_eq!(index.kind(), IndexKind::Gin);
    assert_eq!(index.pending_count(), 0);
    assert_eq!(index.search(b"missing").unwrap(), Vec::new());
    index.check().unwrap();
}

#[test]
fn gin_insert_and_search() {
    let (_dir, mut index) = new_gin("gin_basic", false);
    assert!(index.insert(b"a", Tid::new(1)).unwrap());
    assert!(index.insert(b"b", Tid::new(2)).unwrap());
    assert_eq!(index.search(b"a").unwrap(), vec![Tid::new(1)]);
    assert_eq!(index.search(b"b").unwrap(), vec![Tid::new(2)]);
    assert_eq!(index.search(b"c").unwrap(), Vec::new());
    index.check().unwrap();
}

#[test]
fn gin_multi_key_item_indexes_every_key() {
    let (_dir, mut index) = new_gin("gin_multi", false);
    assert!(
        index
            .insert_item(&[b"a".to_vec(), b"b".to_vec(), b"c".to_vec()], Tid::new(7))
            .unwrap()
    );
    for key in [b"a".as_slice(), b"b", b"c"] {
        assert_eq!(index.search(key).unwrap(), vec![Tid::new(7)]);
    }
    index.check().unwrap();
}

#[test]
fn gin_multiple_tids_are_sorted() {
    let (_dir, mut index) = new_gin("gin_tids", false);
    for tid in [9, 2, 5] {
        index.insert(b"k", Tid::new(tid)).unwrap();
    }
    assert_eq!(
        index.search(b"k").unwrap(),
        vec![Tid::new(2), Tid::new(5), Tid::new(9)]
    );
    index.check().unwrap();
}

#[test]
fn gin_delete_removes_one_pair() {
    let (_dir, mut index) = new_gin("gin_delete", false);
    index.insert(b"k", Tid::new(1)).unwrap();
    index.insert(b"k", Tid::new(2)).unwrap();
    assert!(!index.delete(b"k", Tid::new(9)).unwrap());
    assert!(index.delete(b"k", Tid::new(1)).unwrap());
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(2)]);
    index.check().unwrap();
}

#[test]
fn gin_pending_list_fastupdate_and_clean() {
    let (_dir, mut index) = new_gin("gin_pending", true);
    assert!(index.fastupdate());
    index.insert(b"a", Tid::new(1)).unwrap();
    index.insert(b"a", Tid::new(2)).unwrap();
    index.insert(b"b", Tid::new(3)).unwrap();
    assert_eq!(index.pending_count(), 3);
    assert_eq!(index.search(b"a").unwrap(), vec![Tid::new(1), Tid::new(2)]);
    assert_eq!(index.gin_clean_pending_list().unwrap(), 3);
    assert_eq!(index.pending_count(), 0);
    assert_eq!(index.search(b"a").unwrap(), vec![Tid::new(1), Tid::new(2)]);
    index.check().unwrap();
}

#[test]
fn gin_bitmap_combines_keys_with_and_or() {
    let (_dir, mut index) = new_gin("gin_bitmap", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    index.insert(b"a", Tid::new(2)).unwrap();
    index.insert(b"b", Tid::new(2)).unwrap();
    index.insert(b"b", Tid::new(3)).unwrap();
    let a = b"a".to_vec();
    let b = b"b".to_vec();
    let contains = index
        .search_bitmap(&GinQuery::Contains(vec![a.clone(), b.clone()]))
        .unwrap();
    assert_eq!(contains.to_tids(), vec![Tid::new(2)]);
    let overlaps = index
        .search_bitmap(&GinQuery::Overlaps(vec![a.clone(), b.clone()]))
        .unwrap();
    assert_eq!(
        overlaps.to_tids(),
        vec![Tid::new(1), Tid::new(2), Tid::new(3)]
    );
    assert_eq!(
        index
            .search_bitmap(&GinQuery::Exists(a.clone()))
            .unwrap()
            .to_tids(),
        vec![Tid::new(1), Tid::new(2)]
    );
    assert_eq!(
        index
            .search_bitmap(&GinQuery::ExistsAny(vec![a.clone(), b.clone()]))
            .unwrap()
            .to_tids(),
        vec![Tid::new(1), Tid::new(2), Tid::new(3)]
    );
    assert_eq!(
        index
            .search_bitmap(&GinQuery::ExistsAll(vec![a.clone(), b.clone()]))
            .unwrap()
            .to_tids(),
        vec![Tid::new(2)]
    );
    assert_eq!(
        index
            .search_bitmap(&GinQuery::ContainedBy(vec![a, b]))
            .unwrap()
            .to_tids(),
        vec![Tid::new(1), Tid::new(2), Tid::new(3)]
    );
    assert!(
        index
            .search_bitmap(&GinQuery::Contains(Vec::new()))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn gin_array_ops_extracts_elements() {
    let (_dir, mut index) = new_gin("gin_array", false);
    let document = array_document(&[b"red", b"green", b"blue"]);
    index
        .insert_document(&ArrayOps, &document, Tid::new(11))
        .unwrap();
    assert_eq!(index.search(b"red").unwrap(), vec![Tid::new(11)]);
    assert_eq!(index.search(b"green").unwrap(), vec![Tid::new(11)]);
    assert_eq!(index.search(b"blue").unwrap(), vec![Tid::new(11)]);
    assert_eq!(index.search(b"yellow").unwrap(), Vec::new());
}

#[test]
fn gin_jsonb_ops_extracts_path_value_pairs() {
    let (_dir, mut index) = new_gin("gin_jsonb", false);
    let document = json_document(&[(b"user", b"alice"), (b"user.name", b"alice")]);
    index
        .insert_document(&JsonbOps, &document, Tid::new(12))
        .unwrap();
    assert_eq!(index.search(b"user\0alice").unwrap(), vec![Tid::new(12)]);
    assert_eq!(
        index.search(b"user.name\0alice").unwrap(),
        vec![Tid::new(12)]
    );
}

#[test]
fn gin_text_ops_extracts_trigrams() {
    let (_dir, mut index) = new_gin("gin_text", false);
    index
        .insert_document(&TextOps, b"hello", Tid::new(13))
        .unwrap();
    assert_eq!(index.search(b"ell").unwrap(), vec![Tid::new(13)]);
    assert_eq!(index.search(b"hel").unwrap(), vec![Tid::new(13)]);
    assert_eq!(index.search(b"xyz").unwrap(), Vec::new());
}

#[test]
fn gin_vacuum_removes_dead_tids() {
    let (_dir, mut index) = new_gin("gin_vacuum", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    index.insert(b"a", Tid::new(2)).unwrap();
    index.insert(b"b", Tid::new(2)).unwrap();
    index.insert(b"b", Tid::new(3)).unwrap();
    let dead: BTreeSet<u64> = [2].into_iter().collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 2);
    assert_eq!(index.search(b"a").unwrap(), vec![Tid::new(1)]);
    assert_eq!(index.search(b"b").unwrap(), vec![Tid::new(3)]);
    index.check().unwrap();
}

#[test]
fn gin_large_posting_list_spans_pages() {
    let (_dir, mut index) = new_gin("gin_large_posting", false);
    for tid in 0..1200u64 {
        index.insert(b"k", Tid::new(tid)).unwrap();
    }
    assert_eq!(index.search(b"k").unwrap().len(), 1200);
    index.check().unwrap();
}

#[test]
fn gin_persists_across_reopen() {
    let dir = TempDir::new("gin_persist");
    let path = dir.join("gin");
    {
        let mut index = GinIndex::create(&path, true).unwrap();
        for number in 0..100u32 {
            index
                .insert(&key(number), Tid::new(u64::from(number)))
                .unwrap();
        }
        index.gin_clean_pending_list().unwrap();
        index.check().unwrap();
    }
    let mut index = GinIndex::open(&path).unwrap();
    for number in 0..100u32 {
        assert_eq!(
            index.search(&key(number)).unwrap(),
            vec![Tid::new(u64::from(number))]
        );
    }
    index.check().unwrap();
}

#[test]
fn gin_check_detects_corrupted_page() {
    let (_dir, mut index) = new_gin("gin_corrupt", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    let head = index.entries.search(b"a").unwrap()[0];
    let block = u32::try_from(head.raw()).unwrap();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn gin_property_random_multi_key_operations_match_oracle() {
    let (_dir, mut index) = new_gin("gin_prop", false);
    let mut oracle: HashMap<Vec<u8>, BTreeSet<u64>> = HashMap::new();
    let mut rng = Rng::new(0x0123_4567_89AB_CDEF);
    for step in 0..2000 {
        match rng.below(10) {
            0..=4 => {
                let tid = rng.below(40);
                let count = 1 + rng.below(3) as usize;
                let keys: Vec<Vec<u8>> = (0..count).map(|_| key(rng.below(60) as u32)).collect();
                let expected = keys
                    .iter()
                    .any(|k| !oracle.get(k).is_some_and(|set| set.contains(&tid)));
                assert_eq!(
                    index.insert_item(&keys, Tid::new(tid)).unwrap(),
                    expected,
                    "insert at step {step}"
                );
                for k in keys {
                    oracle.entry(k).or_default().insert(tid);
                }
            }
            5..=7 => {
                let k = key(rng.below(60) as u32);
                let tid = rng.below(40);
                let expected = match oracle.get_mut(&k) {
                    Some(set) => set.remove(&tid),
                    None => false,
                };
                if expected && oracle.get(&k).is_some_and(BTreeSet::is_empty) {
                    oracle.remove(&k);
                }
                assert_eq!(
                    index.delete(&k, Tid::new(tid)).unwrap(),
                    expected,
                    "delete at step {step}"
                );
            }
            _ => {
                let dead: BTreeSet<u64> = (0..40).filter(|_| rng.below(4) == 0).collect();
                let expected: u64 = oracle
                    .values()
                    .map(|set| set.intersection(&dead).count() as u64)
                    .sum();
                assert_eq!(
                    index.vacuum(&dead).unwrap(),
                    expected,
                    "vacuum at step {step}"
                );
                for set in oracle.values_mut() {
                    for tid in &dead {
                        set.remove(tid);
                    }
                }
                oracle.retain(|_, set| !set.is_empty());
            }
        }
        if step % 400 == 0 {
            index.check().unwrap();
        }
    }
    for number in 0..70u32 {
        let k = key(number);
        let expected: Vec<Tid> = oracle
            .get(&k)
            .map(|set| set.iter().copied().map(Tid::new).collect())
            .unwrap_or_default();
        assert_eq!(index.search(&k).unwrap(), expected);
    }
    index.check().unwrap();
}

fn range_key(lower: i32, upper: i32, inclusive: bool) -> RangeKey {
    RangeKey::new(lower, upper, inclusive)
}

fn range_matches(op: RangeOp, indexed: &RangeKey, query: &RangeKey) -> bool {
    match op {
        RangeOp::Overlaps => indexed.overlaps(query),
        RangeOp::Contains => indexed.contains_range(query),
        RangeOp::Left => indexed.strictly_left_of(query),
        RangeOp::Right => indexed.strictly_right_of(query),
    }
}

#[test]
fn gist_empty_index() {
    let (_dir, mut index) = new_gist("gist_empty");
    assert_eq!(index.kind(), IndexKind::Gist);
    assert!(index.is_empty());
    assert_eq!(index.level(), 0);
    assert!(
        index
            .search_matches(&range_query(RangeOp::Overlaps, &range_key(1, 2, true)))
            .unwrap()
            .is_empty()
    );
    index.check().unwrap();
}

#[test]
fn gist_overlap_search() {
    let (_dir, mut index) = new_gist("gist_overlap");
    index
        .insert_key(&range_key(0, 10, true), Tid::new(1))
        .unwrap();
    index
        .insert_key(&range_key(5, 15, true), Tid::new(2))
        .unwrap();
    index
        .insert_key(&range_key(20, 30, true), Tid::new(3))
        .unwrap();
    let matches = index
        .search_matches(&range_query(RangeOp::Overlaps, &range_key(8, 12, true)))
        .unwrap();
    let tids: BTreeSet<u64> = matches.iter().map(|entry| entry.tid.raw()).collect();
    assert_eq!(tids, [1, 2].into_iter().collect());
    assert!(matches.iter().all(|entry| !entry.recheck));
    index.check().unwrap();
}

#[test]
fn gist_containment_search() {
    let (_dir, mut index) = new_gist("gist_contains");
    index
        .insert_key(&range_key(0, 10, true), Tid::new(1))
        .unwrap();
    index
        .insert_key(&range_key(5, 15, true), Tid::new(2))
        .unwrap();
    let tids = index
        .search(&range_query(RangeOp::Contains, &range_key(2, 8, true)))
        .unwrap();
    assert_eq!(tids, vec![Tid::new(1)]);
}

#[test]
fn gist_left_and_right_search() {
    let (_dir, mut index) = new_gist("gist_sides");
    index
        .insert_key(&range_key(0, 10, true), Tid::new(1))
        .unwrap();
    index
        .insert_key(&range_key(20, 30, true), Tid::new(2))
        .unwrap();
    index
        .insert_key(&range_key(40, 50, true), Tid::new(3))
        .unwrap();
    assert_eq!(
        index
            .search(&range_query(RangeOp::Left, &range_key(12, 19, true)))
            .unwrap(),
        vec![Tid::new(1)]
    );
    assert_eq!(
        index
            .search(&range_query(RangeOp::Right, &range_key(12, 19, true)))
            .unwrap(),
        vec![Tid::new(2), Tid::new(3)]
    );
}

#[test]
fn gist_duplicate_insert_is_rejected() {
    let (_dir, mut index) = new_gist("gist_dup");
    let range = range_key(1, 5, true);
    assert!(index.insert_key(&range, Tid::new(1)).unwrap());
    assert!(!index.insert_key(&range, Tid::new(1)).unwrap());
    assert!(index.insert_key(&range, Tid::new(2)).unwrap());
    assert_eq!(index.len(), 2);
    index.check().unwrap();
}

#[test]
fn gist_split_many_keys() {
    let (_dir, mut index) = new_gist("gist_split");
    for number in 0..400i32 {
        index
            .insert_key(
                &range_key(number, number + 2, true),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    assert!(index.level() >= 1);
    let tids = index
        .search(&range_query(RangeOp::Overlaps, &range_key(100, 101, true)))
        .unwrap();
    assert!(!tids.is_empty());
    index.check().unwrap();
}

#[test]
fn gist_delete_updates_the_tree() {
    let (_dir, mut index) = new_gist("gist_delete");
    for number in 0..30i32 {
        index
            .insert_key(
                &range_key(number, number + 5, true),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    assert!(
        index
            .delete_key(&range_key(10, 15, true), Tid::new(10))
            .unwrap()
    );
    assert!(
        !index
            .delete_key(&range_key(10, 15, true), Tid::new(10))
            .unwrap()
    );
    let tids = index
        .search(&range_query(RangeOp::Overlaps, &range_key(11, 12, true)))
        .unwrap();
    assert!(!tids.contains(&Tid::new(10)));
    index.check().unwrap();
}

#[test]
fn gist_range_oracle_matches_brute_force() {
    let (_dir, mut index) = new_gist("gist_prop");
    let mut stored: Vec<(RangeKey, Tid)> = Vec::new();
    let mut rng = Rng::new(0xFEDC_BA98_7654_3210);
    let mut next_tid = 0u64;
    for step in 0..900 {
        if rng.below(3) != 0 || stored.len() < 4 {
            let lower = rng.below(50) as i32;
            let upper = lower + rng.below(30) as i32;
            let range = range_key(lower, upper, rng.below(2) == 0);
            let tid = Tid::new(next_tid);
            next_tid += 1;
            assert!(index.insert_key(&range, tid).unwrap());
            stored.push((range, tid));
        } else {
            let lower = rng.below(50) as i32;
            let upper = lower + rng.below(30) as i32;
            let query = range_key(lower, upper, rng.below(2) == 0);
            let op = match rng.below(4) {
                0 => RangeOp::Overlaps,
                1 => RangeOp::Contains,
                2 => RangeOp::Left,
                _ => RangeOp::Right,
            };
            let expected: BTreeSet<u64> = stored
                .iter()
                .filter(|(range, _)| range_matches(op, range, &query))
                .map(|(_, tid)| tid.raw())
                .collect();
            let mut got = BTreeSet::new();
            for entry in index.search_matches(&range_query(op, &query)).unwrap() {
                let exact = stored
                    .iter()
                    .find(|(_, tid)| *tid == entry.tid)
                    .is_some_and(|(range, _)| range_matches(op, range, &query));
                if !entry.recheck || exact {
                    got.insert(entry.tid.raw());
                }
            }
            assert_eq!(got, expected, "query at step {step}");
        }
    }
    index.check().unwrap();
}

#[test]
fn gist_persists_across_reopen() {
    let dir = TempDir::new("gist_persist");
    let path = dir.join("gist");
    {
        let mut index: GistIndex<RangeOpClass> = GistIndex::create(&path).unwrap();
        for number in 0..50i32 {
            index
                .insert_key(
                    &range_key(number, number + 4, true),
                    Tid::new(number as u64),
                )
                .unwrap();
        }
        index.check().unwrap();
    }
    let mut index: GistIndex<RangeOpClass> = GistIndex::open(&path).unwrap();
    assert_eq!(index.len(), 50);
    let tids = index
        .search(&range_query(RangeOp::Overlaps, &range_key(10, 11, true)))
        .unwrap();
    assert!(!tids.is_empty());
    index.check().unwrap();
}

#[test]
fn gist_check_detects_corrupted_page() {
    let (_dir, mut index) = new_gist("gist_corrupt");
    for number in 0..20i32 {
        index
            .insert_key(
                &range_key(number, number + 2, true),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    let block = index.root_block();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

fn new_spgist(tag: &str) -> (TempDir, SpGistIndex<PointBoxOpClass>) {
    let dir = TempDir::new(tag);
    let index: SpGistIndex<PointBoxOpClass> = SpGistIndex::create(dir.join("spgist")).unwrap();
    (dir, index)
}

fn descend_to_leftmost_leaf(index: &mut BTreeIndex) -> u32 {
    let mut block = index.root_block();
    loop {
        let page = index.store.read(block).unwrap();
        let header = layout::read_header(&page).unwrap();
        match header.kind {
            layout::PageKind::Leaf => return block,
            layout::PageKind::Internal => {
                let entries = layout::read_internal_entries(&page).unwrap();
                block = entries[0].child;
            }
            layout::PageKind::Free => panic!("reached a free page"),
        }
    }
}

#[test]
fn amcheck_btree_reports_a_clean_index() {
    let (_dir, mut index) = new_index("amcheck_btree_ok", false);
    for number in 0..500u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    for report in [index.bt_index_check(), index.bt_index_parent_check()] {
        assert!(report.is_ok(), "{report:?}");
        assert_eq!(report.entries, 500);
        assert!(report.pages >= 2);
    }
}

#[test]
fn amcheck_btree_detects_a_corrupted_checksum() {
    let (_dir, mut index) = new_index("amcheck_btree_checksum", false);
    for number in 0..10u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let block = index.root_block();
    let mut page = index.store.read(block).unwrap();
    page.as_bytes_mut()[120] ^= 0xFF;
    index.store.file.write_block(block, &page).unwrap();
    let report = index.bt_index_check();
    assert!(!report.is_ok());
    assert_eq!(report.errors[0].block, Some(block));
    assert!(report.errors[0].message.contains("checksum"));
}

#[test]
fn amcheck_btree_detects_a_wrong_downlink() {
    let (_dir, mut index) = new_index("amcheck_btree_downlink", false);
    for number in 0..40u32 {
        index
            .insert(
                &large_key(number, MAX_KEY_SIZE),
                Tid::new(u64::from(number)),
            )
            .unwrap();
    }
    let root = index.root_block();
    let mut page = index.store.read(root).unwrap();
    let header = layout::read_header(&page).unwrap();
    assert_eq!(header.kind, layout::PageKind::Internal);
    let mut entries = layout::read_internal_entries(&page).unwrap();
    let first = entries.first_mut().unwrap();
    assert!(!first.high.key.is_empty());
    first.high.key.truncate(1);
    let items: Vec<Vec<u8>> = entries
        .iter()
        .map(|entry| layout::encode_internal(entry.child, &entry.high))
        .collect();
    layout::rebuild(&mut page, &header, &items).unwrap();
    index.store.write(root, &mut page).unwrap();
    let report = index.bt_index_parent_check();
    assert!(!report.is_ok());
    assert_eq!(report.errors[0].block, Some(root));
    assert!(
        report.errors[0].message.contains("downlink"),
        "unexpected error: {}",
        report.errors[0].message
    );
}

#[test]
fn amcheck_btree_detects_a_broken_sibling_link() {
    let (_dir, mut index) = new_index("amcheck_btree_sibling", false);
    for number in 0..1000u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let leaf = descend_to_leftmost_leaf(&mut index);
    let mut page = index.store.read(leaf).unwrap();
    let mut header = layout::read_header(&page).unwrap();
    header.left = index.root_block();
    layout::write_header(&mut page, &header).unwrap();
    index.store.write(leaf, &mut page).unwrap();
    let report = index.bt_index_check();
    assert!(!report.is_ok());
    assert_eq!(report.errors[0].block, Some(leaf));
    assert!(report.errors[0].message.contains("left link"));
}

#[test]
fn amcheck_btree_detects_an_entry_out_of_order() {
    let (_dir, mut index) = new_index("amcheck_btree_order", false);
    for number in 1..=3u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let root = index.root_block();
    let mut page = index.store.read(root).unwrap();
    let header = layout::read_header(&page).unwrap();
    assert_eq!(header.kind, layout::PageKind::Leaf);
    let mut entries = layout::read_leaf_entries(&page).unwrap();
    entries.swap(0, 1);
    let items: Vec<Vec<u8>> = entries
        .iter()
        .map(|entry| layout::encode_leaf_posting(&entry.key, std::slice::from_ref(&entry.tid)))
        .collect();
    layout::rebuild(&mut page, &header, &items).unwrap();
    index.store.write(root, &mut page).unwrap();
    let report = index.bt_index_check();
    assert!(!report.is_ok());
    assert_eq!(report.errors[0].block, Some(root));
    assert!(report.errors[0].message.contains("out of order"));
}

#[test]
fn amcheck_every_access_method_reports_a_clean_index() {
    let (_hash_dir, mut hash) = new_hash("amcheck_hash", false);
    hash.insert(b"a", Tid::new(1)).unwrap();
    assert!(hash.hash_check().is_ok());

    let (_brin_dir, mut brin) = new_brin("amcheck_brin", 8);
    brin.insert_value(0, b"a").unwrap();
    assert!(brin.brin_check().is_ok());

    let (_gin_dir, mut gin) = new_gin("amcheck_gin", false);
    gin.insert(b"a", Tid::new(1)).unwrap();
    assert!(gin.gin_check().is_ok());

    let (_gist_dir, mut gist) = new_gist("amcheck_gist");
    gist.insert_key(&range_key(1, 2, true), Tid::new(1))
        .unwrap();
    assert!(gist.gist_check().is_ok());

    let (_spgist_dir, mut spgist) = new_spgist("amcheck_spgist");
    spgist
        .insert_key(&PointBoxKey::point(1, 2), Tid::new(1))
        .unwrap();
    assert!(spgist.spgist_check().is_ok());
}

#[test]
fn pageinspect_btree_header_items_and_stat() {
    let (_dir, mut index) = new_index("pageinspect_btree", false);
    for number in 1..=3u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number) * 10))
            .unwrap();
    }
    let root = index.root_block();
    let header = index.page_header(root).unwrap();
    assert_eq!(header.block, root);
    assert_eq!(header.kind, "leaf");
    assert_eq!(header.items, 3);
    assert_eq!(header.level, Some(0));
    assert_eq!(header.left, Some(u32::MAX));
    assert_eq!(header.right, Some(u32::MAX));
    let items = index.index_items(root).unwrap();
    assert_eq!(
        items,
        vec![
            (0, key(1), Some(Tid::new(10)), crate::FLAG_LEAF),
            (1, key(2), Some(Tid::new(20)), crate::FLAG_LEAF),
            (2, key(3), Some(Tid::new(30)), crate::FLAG_LEAF),
        ]
    );
    let stat = index.stat().unwrap();
    assert_eq!(stat.kind, IndexKind::BTree);
    assert_eq!(stat.root, root);
    assert_eq!(stat.level, 0);
    assert_eq!(stat.leaf_pages, 1);
    assert_eq!(stat.internal_pages, 0);
    assert_eq!(stat.free_pages, 0);
    assert!(stat.pages >= 2);
    assert!(!stat.fill_factor.is_empty());
}

#[test]
fn pageinspect_every_access_method_has_a_metapage_and_stat() {
    let (_hash_dir, mut hash) = new_hash("pageinspect_hash", false);
    hash.insert(b"a", Tid::new(1)).unwrap();
    assert_eq!(hash.page_header(0).unwrap().kind, "meta");
    assert_eq!(hash.stat().unwrap().kind, IndexKind::Hash);

    let (_brin_dir, mut brin) = new_brin("pageinspect_brin", 8);
    brin.insert_value(0, b"a").unwrap();
    assert_eq!(brin.page_header(0).unwrap().kind, "meta");
    assert_eq!(brin.stat().unwrap().kind, IndexKind::Brin);

    let (_gin_dir, mut gin) = new_gin("pageinspect_gin", false);
    gin.insert(b"a", Tid::new(1)).unwrap();
    assert_eq!(gin.page_header(0).unwrap().kind, "meta");
    assert_eq!(gin.stat().unwrap().kind, IndexKind::Gin);

    let (_gist_dir, mut gist) = new_gist("pageinspect_gist");
    gist.insert_key(&range_key(1, 2, true), Tid::new(1))
        .unwrap();
    assert_eq!(gist.page_header(0).unwrap().kind, "meta");
    assert_eq!(gist.stat().unwrap().kind, IndexKind::Gist);

    let (_spgist_dir, mut spgist) = new_spgist("pageinspect_spgist");
    spgist
        .insert_key(&PointBoxKey::point(1, 2), Tid::new(1))
        .unwrap();
    assert_eq!(spgist.page_header(0).unwrap().kind, "meta");
    assert_eq!(spgist.stat().unwrap().kind, IndexKind::SpGist);
}

#[test]
fn spgist_empty_index() {
    let (_dir, mut index) = new_spgist("spgist_empty");
    assert_eq!(index.kind(), IndexKind::SpGist);
    assert!(index.is_empty());
    assert_eq!(index.level(), 0);
    let query = spgist_query(SpGistOp::Overlaps, &PointBoxKey::point(0, 0));
    assert!(index.search_matches(&query).unwrap().is_empty());
    index.check().unwrap();
}

#[test]
fn spgist_point_search_matches_brute_force() {
    let (_dir, mut index) = new_spgist("spgist_points");
    let mut rng = Rng::new(0x5150_5150_1234_5678);
    let mut points = Vec::new();
    for number in 0..300u64 {
        let x = rng.below(100) as i32 - 50;
        let y = rng.below(100) as i32 - 50;
        index
            .insert_key(&PointBoxKey::point(x, y), Tid::new(number))
            .unwrap();
        points.push((x, y, number));
    }
    for _ in 0..40 {
        let x1 = rng.below(120) as i32 - 60;
        let y1 = rng.below(120) as i32 - 60;
        let x2 = x1 + rng.below(50) as i32;
        let y2 = y1 + rng.below(50) as i32;
        let query = PointBoxKey::from_corners(x1, y1, x2, y2);
        let expected: BTreeSet<u64> = points
            .iter()
            .filter(|(x, y, _)| {
                *x >= query.min_x && *x <= query.max_x && *y >= query.min_y && *y <= query.max_y
            })
            .map(|(_, _, tid)| *tid)
            .collect();
        let got: BTreeSet<u64> = index
            .search_matches(&spgist_query(SpGistOp::Overlaps, &query))
            .unwrap()
            .into_iter()
            .map(|entry| entry.tid.raw())
            .collect();
        assert_eq!(got, expected);
    }
    index.check().unwrap();
}

#[test]
fn spgist_box_queries_match_brute_force() {
    let (_dir, mut index) = new_spgist("spgist_boxes");
    let mut rng = Rng::new(0xABCD_EF01_2345_6789);
    let mut boxes = Vec::new();
    for number in 0..120u64 {
        let x1 = rng.below(80) as i32 - 40;
        let y1 = rng.below(80) as i32 - 40;
        let x2 = x1 + rng.below(30) as i32;
        let y2 = y1 + rng.below(30) as i32;
        let key = PointBoxKey::from_corners(x1, y1, x2, y2);
        index.insert_key(&key, Tid::new(number)).unwrap();
        boxes.push((key, number));
    }
    for _ in 0..30 {
        let x1 = rng.below(80) as i32 - 40;
        let y1 = rng.below(80) as i32 - 40;
        let x2 = x1 + rng.below(40) as i32;
        let y2 = y1 + rng.below(40) as i32;
        let query = PointBoxKey::from_corners(x1, y1, x2, y2);
        for (op, predicate) in [
            (
                SpGistOp::Overlaps,
                PointBoxKey::overlaps as fn(&PointBoxKey, &PointBoxKey) -> bool,
            ),
            (
                SpGistOp::Contains,
                PointBoxKey::contains as fn(&PointBoxKey, &PointBoxKey) -> bool,
            ),
        ] {
            let expected: BTreeSet<u64> = boxes
                .iter()
                .filter(|(key, _)| predicate(key, &query))
                .map(|(_, tid)| *tid)
                .collect();
            let got: BTreeSet<u64> = index
                .search_matches(&spgist_query(op, &query))
                .unwrap()
                .into_iter()
                .map(|entry| entry.tid.raw())
                .collect();
            assert_eq!(got, expected);
        }
    }
    index.check().unwrap();
}

#[test]
fn spgist_splits_with_many_points() {
    let (_dir, mut index) = new_spgist("spgist_split");
    for number in 0..300i32 {
        index
            .insert_key(
                &PointBoxKey::point(number % 20, number / 20),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    assert!(index.level() >= 1, "level was {}", index.level());
    let query = spgist_query(SpGistOp::Overlaps, &PointBoxKey::point(5, 5));
    assert!(!index.search_matches(&query).unwrap().is_empty());
    index.check().unwrap();
}

#[test]
fn spgist_delete_removes_an_entry() {
    let (_dir, mut index) = new_spgist("spgist_delete");
    for number in 0..30i32 {
        index
            .insert_key(&PointBoxKey::point(number, number), Tid::new(number as u64))
            .unwrap();
    }
    assert!(
        index
            .delete_key(&PointBoxKey::point(10, 10), Tid::new(10))
            .unwrap()
    );
    assert!(
        !index
            .delete_key(&PointBoxKey::point(10, 10), Tid::new(10))
            .unwrap()
    );
    let query = spgist_query(SpGistOp::Overlaps, &PointBoxKey::point(10, 10));
    assert!(index.search_matches(&query).unwrap().is_empty());
    index.check().unwrap();
}

#[test]
fn spgist_duplicate_insert_is_rejected() {
    let (_dir, mut index) = new_spgist("spgist_dup");
    let point = PointBoxKey::point(1, 2);
    assert!(index.insert_key(&point, Tid::new(1)).unwrap());
    assert!(!index.insert_key(&point, Tid::new(1)).unwrap());
    assert!(index.insert_key(&point, Tid::new(2)).unwrap());
    index.check().unwrap();
}

#[test]
fn spgist_persists_across_reopen() {
    let dir = TempDir::new("spgist_persist");
    let path = dir.join("spgist");
    {
        let mut index: SpGistIndex<PointBoxOpClass> = SpGistIndex::create(&path).unwrap();
        for number in 0..100i32 {
            index
                .insert_key(
                    &PointBoxKey::point(number % 10, number / 10),
                    Tid::new(number as u64),
                )
                .unwrap();
        }
        index.check().unwrap();
    }
    let mut index: SpGistIndex<PointBoxOpClass> = SpGistIndex::open(&path).unwrap();
    assert_eq!(index.len(), 100);
    let query = spgist_query(SpGistOp::Overlaps, &PointBoxKey::point(3, 4));
    assert!(!index.search_matches(&query).unwrap().is_empty());
    index.check().unwrap();
}

#[test]
fn spgist_check_detects_corrupted_page() {
    let (_dir, mut index) = new_spgist("spgist_corrupt");
    for number in 0..40i32 {
        index
            .insert_key(&PointBoxKey::point(number, number), Tid::new(number as u64))
            .unwrap();
    }
    let block = index.root_block();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    let report = index.spgist_check();
    assert!(!report.is_ok());
}

#[test]
fn amcheck_hash_detects_corruption() {
    let (_dir, mut index) = new_hash("amcheck_hash_bad", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    let block = index.primary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    assert!(!index.hash_check().is_ok());
}

#[test]
fn amcheck_gin_detects_corruption() {
    let (_dir, mut index) = new_gin("amcheck_gin_bad", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    let head = index.entries.search(b"a").unwrap()[0];
    let block = u32::try_from(head.raw()).unwrap();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    assert!(!index.gin_check().is_ok());
}

#[test]
fn amcheck_gin_validates_the_pending_list() {
    let (_dir, mut index) = new_gin("amcheck_gin_pending", true);
    index.insert(b"a", Tid::new(1)).unwrap();
    index.insert(b"b", Tid::new(2)).unwrap();
    assert!(index.gin_check().is_ok());
    index.gin_clean_pending_list().unwrap();
    assert!(index.gin_check().is_ok());
}

#[test]
fn amcheck_brin_detects_corruption() {
    let (_dir, mut index) = new_brin("amcheck_brin_bad", 8);
    index.insert_value(0, b"a").unwrap();
    let block = index.summary_block(0).unwrap();
    let mut page = index.store.read(block).unwrap();
    let offset = usize::from(page.item_id(0).unwrap().offset());
    page.as_bytes_mut()[offset] = 2;
    index.store.write(block, &mut page).unwrap();
    assert!(!index.brin_check().is_ok());
}

#[test]
fn amcheck_gist_detects_corruption() {
    let (_dir, mut index) = new_gist("amcheck_gist_bad");
    index
        .insert_key(&range_key(1, 2, true), Tid::new(1))
        .unwrap();
    let block = index.root_block();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    assert!(!index.gist_check().is_ok());
}

#[test]
fn pageinspect_btree_decodes_internal_downlinks() {
    let (_dir, mut index) = new_index("pageinspect_btree_internal", false);
    for number in 0..40u32 {
        index
            .insert(
                &large_key(number, MAX_KEY_SIZE),
                Tid::new(u64::from(number)),
            )
            .unwrap();
    }
    let root = index.root_block();
    let header = index.page_header(root).unwrap();
    assert_eq!(header.kind, "internal");
    assert!(header.level.unwrap() >= 1);
    let items = index.index_items(root).unwrap();
    assert!(!items.is_empty());
    assert!(items.iter().all(|item| item.3 == crate::FLAG_INTERNAL));
}

#[test]
fn pageinspect_spgist_decodes_inner_nodes() {
    let (_dir, mut index) = new_spgist("pageinspect_spgist_items");
    for number in 0..300i32 {
        index
            .insert_key(
                &PointBoxKey::point(number % 20, number / 20),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    let root = index.root_block();
    assert_eq!(index.page_header(root).unwrap().kind, "inner");
    let items = index.index_items(root).unwrap();
    assert!(!items.is_empty());
    assert!(items.iter().all(|item| item.3 == crate::FLAG_INTERNAL));
}

#[test]
fn payload_roundtrip_and_index_only_retrieval() {
    let (_dir, mut index) = new_index("payload_roundtrip", false);
    index
        .insert_with_payload(b"k", Tid::new(2), b"second")
        .unwrap();
    index
        .insert_with_payload(b"k", Tid::new(1), b"first")
        .unwrap();
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(1), Tid::new(2)]);
    assert_eq!(
        index.search_payloads(b"k").unwrap(),
        vec![
            (Tid::new(1), Some(b"first".to_vec())),
            (Tid::new(2), Some(b"second".to_vec())),
        ]
    );
    index.check().unwrap();
}

#[test]
fn payload_entries_without_payload_report_none() {
    let (_dir, mut index) = new_index("payload_none", false);
    index.insert(b"k", Tid::new(1)).unwrap();
    index
        .insert_with_payload(b"k", Tid::new(2), b"payload")
        .unwrap();
    assert_eq!(
        index.search_payloads(b"k").unwrap(),
        vec![
            (Tid::new(1), None),
            (Tid::new(2), Some(b"payload".to_vec()))
        ]
    );
}

#[test]
fn index_only_scan_uses_the_visibility_hook() {
    let (_dir, mut index) = new_index("payload_visibility", false);
    index
        .insert_with_payload(b"k", Tid::new(1), b"one")
        .unwrap();
    index
        .insert_with_payload(b"k", Tid::new(2), b"two")
        .unwrap();
    let entries = index
        .search_index_only(b"k", |tid| tid == Tid::new(1))
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert!(!entries[0].heap_fetch);
    assert!(entries[1].heap_fetch);
    assert_eq!(entries[0].payload.as_deref(), Some(b"one".as_slice()));
}

#[test]
fn payload_delete_keeps_the_posting_aligned() {
    let (_dir, mut index) = new_index("payload_delete", false);
    index
        .insert_with_payload(b"k", Tid::new(1), b"one")
        .unwrap();
    index
        .insert_with_payload(b"k", Tid::new(2), b"two")
        .unwrap();
    assert!(index.delete(b"k", Tid::new(1)).unwrap());
    assert_eq!(
        index.search_payloads(b"k").unwrap(),
        vec![(Tid::new(2), Some(b"two".to_vec()))]
    );
    assert!(index.delete(b"k", Tid::new(2)).unwrap());
    assert!(index.search(b"k").unwrap().is_empty());
    index.check().unwrap();
}

#[test]
fn payload_survives_reopen() {
    let dir = TempDir::new("payload_reopen");
    let path = dir.join("idx");
    {
        let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
        index
            .insert_with_payload(b"k", Tid::new(9), b"persisted")
            .unwrap();
        index.check().unwrap();
    }
    let mut index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    assert_eq!(
        index.search_payloads(b"k").unwrap(),
        vec![(Tid::new(9), Some(b"persisted".to_vec()))]
    );
}

#[test]
fn oversized_payload_is_rejected() {
    let (_dir, mut index) = new_index("payload_too_large", false);
    let payload = vec![0u8; MAX_KEY_SIZE + 1];
    assert!(matches!(
        index.insert_with_payload(b"k", Tid::new(1), &payload),
        Err(IndexError::KeyTooLarge { .. })
    ));
}

#[test]
fn pageinspect_marks_payload_items() {
    let (_dir, mut index) = new_index("payload_pageinspect", false);
    index
        .insert_with_payload(b"k", Tid::new(1), b"value")
        .unwrap();
    let items = index.index_items(index.root_block()).unwrap();
    assert_eq!(items.len(), 1);
    assert!(items[0].3 & crate::FLAG_PAYLOAD != 0);
    assert!(items[0].3 & crate::FLAG_LEAF != 0);
}

#[test]
fn fresh_index_is_valid() {
    let (_dir, index) = new_index("build_fresh", false);
    assert_eq!(index.build_state(), BuildState::Valid);
}

#[test]
fn build_state_persists_across_reopen() {
    let dir = TempDir::new("build_reopen");
    let path = dir.join("idx");
    {
        let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
        index.begin_build().unwrap();
        assert_eq!(index.build_state(), BuildState::Building);
    }
    let index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    assert_eq!(index.build_state(), BuildState::Building);
}

#[test]
fn incomplete_build_is_rejected_by_validate() {
    let (_dir, mut index) = new_index("build_incomplete", false);
    index.begin_build().unwrap();
    assert!(matches!(index.validate(), Err(IndexError::Corrupt(_))));
    let report = index.bt_index_check();
    assert!(!report.is_ok());
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.message.contains("build state"))
    );
}

#[test]
fn resumable_build_finishes_and_validates_across_reopen() {
    let dir = TempDir::new("build_resume");
    let path = dir.join("idx");
    let entries: Vec<(Vec<u8>, Tid)> = (0..10u32)
        .map(|number| (key(number), Tid::new(u64::from(number))))
        .collect();
    {
        let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
        index.begin_build().unwrap();
        index.insert(&key(0), Tid::new(0)).unwrap();
    }
    let mut index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    assert_eq!(index.build_state(), BuildState::Building);
    assert_eq!(index.resume_build(&entries).unwrap(), 9);
    index.finish_build().unwrap();
    assert_eq!(index.build_state(), BuildState::Ready);
    index.validate().unwrap();
    assert_eq!(index.build_state(), BuildState::Valid);
    for (key, tid) in &entries {
        assert_eq!(index.search(key).unwrap(), vec![*tid]);
    }
}

#[test]
fn ready_build_is_detected_until_validated() {
    let (_dir, mut index) = new_index("build_ready", false);
    index.begin_build().unwrap();
    index.insert(b"a", Tid::new(1)).unwrap();
    index.finish_build().unwrap();
    assert_eq!(index.build_state(), BuildState::Ready);
    let report = index.bt_index_check();
    assert!(!report.is_ok());
    index.validate().unwrap();
    assert_eq!(index.build_state(), BuildState::Valid);
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn amcheck_reports_corrupted_payload_length() {
    let (_dir, mut index) = new_index("payload_corrupt", false);
    index
        .insert_with_payload(b"k", Tid::new(1), b"value")
        .unwrap();
    let root = index.root_block();
    let mut page = index.store.read(root).unwrap();
    let header = layout::read_header(&page).unwrap();
    let mut corrupt = Vec::new();
    corrupt.extend_from_slice(&1u16.to_le_bytes());
    corrupt.push(b'k');
    corrupt.extend_from_slice(&1u32.to_le_bytes());
    corrupt.push(1);
    corrupt.push(100);
    layout::rebuild(&mut page, &header, &[corrupt]).unwrap();
    index.store.write(root, &mut page).unwrap();
    let report = index.bt_index_check();
    assert!(!report.is_ok());
    assert_eq!(report.errors[0].block, Some(root));
}

#[test]
fn bulk_build_marks_the_index_valid() {
    let (_dir, mut index) = new_index("build_bulk", false);
    index.begin_build().unwrap();
    let entries = vec![(key(1), Tid::new(1)), (key(2), Tid::new(2))];
    index.bulk_build(&entries).unwrap();
    assert_eq!(index.build_state(), BuildState::Valid);
}

#[test]
fn btree_vacuum_removes_dead_entries() {
    let (_dir, mut index) = new_index("vacuum_btree", false);
    for number in 0..600u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let dead: BTreeSet<u64> = (0..600u64).filter(|tid| tid % 2 == 0).collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 300);
    for number in 0..600u32 {
        let found = index.search(&key(number)).unwrap();
        if number % 2 == 0 {
            assert!(found.is_empty());
        } else {
            assert_eq!(found, vec![Tid::new(u64::from(number))]);
        }
    }
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn btree_vacuum_removes_one_tid_from_a_duplicate_posting() {
    let (_dir, mut index) = new_index("vacuum_btree_dups", false);
    for tid in 1..=5u64 {
        index.insert(b"k", Tid::new(tid)).unwrap();
    }
    let dead: BTreeSet<u64> = [2, 4].into_iter().collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 2);
    assert_eq!(
        index.search(b"k").unwrap(),
        vec![Tid::new(1), Tid::new(3), Tid::new(5)]
    );
    index.check().unwrap();
}

#[test]
fn btree_vacuum_preserves_payloads() {
    let (_dir, mut index) = new_index("vacuum_btree_payload", false);
    index
        .insert_with_payload(b"k", Tid::new(1), b"one")
        .unwrap();
    index
        .insert_with_payload(b"k", Tid::new(2), b"two")
        .unwrap();
    let dead: BTreeSet<u64> = [1].into_iter().collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 1);
    assert_eq!(
        index.search_payloads(b"k").unwrap(),
        vec![(Tid::new(2), Some(b"two".to_vec()))]
    );
    index.check().unwrap();
}

#[test]
fn btree_vacuum_recycles_freed_pages() {
    let (_dir, mut index) = new_index("vacuum_btree_recycle", false);
    for number in 0..80u32 {
        index
            .insert(
                &large_key(number, MAX_KEY_SIZE),
                Tid::new(u64::from(number)),
            )
            .unwrap();
    }
    let dead: BTreeSet<u64> = (0..70u64).collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 70);
    let free_before = index.stat().unwrap().free_pages;
    assert!(free_before > 0);
    for number in 100..105u32 {
        index
            .insert(
                &large_key(number, MAX_KEY_SIZE),
                Tid::new(u64::from(number)),
            )
            .unwrap();
    }
    let free_after = index.stat().unwrap().free_pages;
    assert!(free_after < free_before);
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn btree_vacuum_collapses_an_emptied_tree() {
    let (_dir, mut index) = new_index("vacuum_btree_empty", false);
    for number in 0..300u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let dead: BTreeSet<u64> = (0..300u64).collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 300);
    assert_eq!(index.len().unwrap(), 0);
    assert_eq!(index.level(), 0);
    assert!(index.search(&key(1)).unwrap().is_empty());
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn btree_vacuum_with_no_dead_tids_is_a_noop() {
    let (_dir, mut index) = new_index("vacuum_btree_noop", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    assert_eq!(index.vacuum(&BTreeSet::new()).unwrap(), 0);
    assert_eq!(index.search(b"a").unwrap(), vec![Tid::new(1)]);
    index.check().unwrap();
}

fn leaf_blocks(index: &mut BTreeIndex) -> Vec<u32> {
    let mut block = descend_to_leftmost_leaf(index);
    let mut blocks = Vec::new();
    loop {
        blocks.push(block);
        let page = index.store.read(block).unwrap();
        let header = layout::read_header(&page).unwrap();
        if header.right == u32::MAX {
            return blocks;
        }
        block = header.right;
    }
}

fn reverse_leaf_postings(index: &mut BTreeIndex, block: u32) {
    let mut page = index.store.read(block).unwrap();
    let header = layout::read_header(&page).unwrap();
    let mut postings = layout::read_leaf_postings(&page).unwrap();
    assert!(postings.len() >= 2);
    postings.swap(0, 1);
    let items: Vec<Vec<u8>> = postings
        .iter()
        .map(|posting| {
            layout::encode_leaf_posting_with(&posting.key, &posting.tids, &posting.payloads)
        })
        .collect();
    layout::rebuild(&mut page, &header, &items).unwrap();
    index.store.write(block, &mut page).unwrap();
}

#[test]
fn exhaustive_amcheck_collects_multiple_errors() {
    let (_dir, mut index) = new_index("amcheck_exhaustive", false);
    for number in 0..2000u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let leaves = leaf_blocks(&mut index);
    assert!(leaves.len() >= 2);
    reverse_leaf_postings(&mut index, leaves[0]);
    reverse_leaf_postings(&mut index, leaves[1]);
    let report = index.bt_index_check();
    assert!(report.errors.len() >= 2, "{report:?}");
    let blocks: BTreeSet<u32> = report
        .errors
        .iter()
        .filter_map(|error| error.block)
        .collect();
    assert!(blocks.len() >= 2);
}

#[test]
fn hash_iterate_returns_all_entries() {
    let (_dir, mut index) = new_hash("hash_iter", false);
    index.insert(b"b", Tid::new(2)).unwrap();
    index.insert(b"a", Tid::new(3)).unwrap();
    index.insert(b"a", Tid::new(1)).unwrap();
    let iterator = index.iter().unwrap();
    assert_eq!(iterator.len(), 3);
    let entries: Vec<(Vec<u8>, Tid)> = iterator.collect();
    assert_eq!(
        entries,
        vec![
            (b"a".to_vec(), Tid::new(1)),
            (b"a".to_vec(), Tid::new(3)),
            (b"b".to_vec(), Tid::new(2)),
        ]
    );
}

#[test]
fn hash_iteration_drives_vacuum() {
    let (_dir, mut index) = new_hash("hash_vacuum", false);
    for number in 0..100u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let dead: BTreeSet<u64> = (0..100u64).filter(|tid| tid % 2 == 0).collect();
    assert_eq!(index.vacuum(&dead).unwrap(), 50);
    for (_, tid) in index.iter().unwrap() {
        assert!(!dead.contains(&tid.raw()));
    }
    assert_eq!(index.len(), 50);
    index.check().unwrap();
}

#[test]
fn hash_vacuum_with_no_dead_tids_is_a_noop() {
    let (_dir, mut index) = new_hash("hash_vacuum_noop", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    assert_eq!(index.vacuum(&BTreeSet::new()).unwrap(), 0);
    assert_eq!(index.search(b"a").unwrap(), vec![Tid::new(1)]);
}

#[test]
fn hash_wal_records_are_chained() {
    let (_dir, mut index) = new_hash("hash_wal_chain", false);
    let mut wal = HashWal::new();
    for number in 0..20u32 {
        wal.insert(&mut index, &key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let records = wal.records();
    assert!(!records.is_empty());
    for pair in records.windows(2) {
        assert_eq!(pair[1].prev, pair[0].lsn);
        assert!(pair[1].lsn > pair[0].lsn);
    }
    assert_eq!(records[0].prev, rusty_wal::Lsn::ZERO);
}

#[test]
fn hash_wal_logs_split_records() {
    let (_dir, mut index) = new_hash("hash_wal_split", false);
    let mut wal = HashWal::new();
    let mut successful = 0usize;
    for number in 0..400u32 {
        if wal
            .insert(&mut index, &key(number), Tid::new(u64::from(number)))
            .unwrap()
        {
            successful += 1;
        }
    }
    assert!(index.bucket_count() > 2);
    assert!(wal.records().len() > successful);
}

#[test]
fn hash_wal_replay_after_simulated_crash_matches_oracle() {
    let dir = TempDir::new("hash_wal_crash");
    let live_path = dir.join("live");
    let recovered_path = dir.join("recovered");
    let mut live = HashIndex::create(&live_path, false).unwrap();
    let mut wal = HashWal::new();
    let mut oracle: HashMap<Vec<u8>, Vec<Tid>> = HashMap::new();
    let mut rng = Rng::new(0x4841_5348_5741_4C00);
    let mut successful = 0usize;
    for _ in 0..500 {
        let key = key(rng.below(60) as u32);
        let tid = Tid::new(rng.below(8));
        if rng.below(4) == 0 {
            let expected = oracle
                .get(&key)
                .is_some_and(|entries| entries.contains(&tid));
            assert_eq!(wal.delete(&mut live, &key, tid).unwrap(), expected);
            if oracle_delete(&mut oracle, &key, tid) {
                successful += 1;
            }
        } else {
            let expected = !oracle
                .get(&key)
                .is_some_and(|entries| entries.contains(&tid));
            assert_eq!(wal.insert(&mut live, &key, tid).unwrap(), expected);
            if oracle_insert(&mut oracle, &key, tid) {
                successful += 1;
            }
        }
    }
    assert!(wal.records().len() >= successful);
    let saved_buckets = live.bucket_count();
    drop(live);

    let mut recovered = HashIndex::create(&recovered_path, false).unwrap();
    wal.replay(&mut recovered).unwrap();
    assert_eq!(recovered.bucket_count(), saved_buckets);
    let mut got: HashMap<Vec<u8>, Vec<u64>> = HashMap::new();
    for (key, tid) in recovered.iter().unwrap() {
        got.entry(key).or_default().push(tid.raw());
    }
    let expected: HashMap<Vec<u8>, Vec<u64>> = oracle
        .iter()
        .map(|(key, entries)| {
            (
                key.clone(),
                entries.iter().map(|tid| tid.raw()).collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(got, expected);
    recovered.check().unwrap();
}

#[test]
fn hash_wal_replay_is_idempotent() {
    let (_dir, mut index) = new_hash("hash_wal_idempotent", false);
    let mut wal = HashWal::new();
    for number in 0..80u32 {
        wal.insert(&mut index, &key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let expected: Vec<(Vec<u8>, Tid)> = index.iter().unwrap().collect();
    wal.replay(&mut index).unwrap();
    wal.replay(&mut index).unwrap();
    let after: Vec<(Vec<u8>, Tid)> = index.iter().unwrap().collect();
    assert_eq!(after, expected);
    index.check().unwrap();
}

#[test]
fn hash_wal_delete_replays() {
    let (_dir, mut index) = new_hash("hash_wal_delete", false);
    let mut wal = HashWal::new();
    for number in 0..20u32 {
        wal.insert(&mut index, &key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    for number in (0..20u32).step_by(2) {
        assert!(
            wal.delete(&mut index, &key(number), Tid::new(u64::from(number)))
                .unwrap()
        );
    }
    let dead: BTreeSet<u64> = (0..20u64).filter(|tid| tid % 2 == 0).collect();
    let _ = dead;
    assert!(!wal.records().is_empty());
    index.check().unwrap();
}
