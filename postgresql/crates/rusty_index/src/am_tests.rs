//! Cross-access-method tests for the hash, BRIN, GIN, GiST and SP-GiST indexes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use rusty_wal::{
    DEFAULT_SEGMENT_SIZE, Lsn, ResourceManager, TimelineId, WalConfig, WalReader, WalWriter,
};

use crate::layout;
use crate::{
    ArrayOps, BTreeIndex, BTreeRedo, BloatEstimate, BloomIndex, BrinIndex, BrinOpClass, BuildState,
    GinIndex, GinQuery, GistIndex, HashIndex, HashRedo, HashWal, Inclusion, IndexAm, IndexError,
    IndexKind, IndexReport, IndexStatistics, JsonbOps, MAX_KEY_SIZE, MinMax, MinMaxMulti,
    PageInspect, PointBoxKey, PointBoxOpClass, RangeKey, RangeOp, RangeOpClass, SpGistIndex,
    SpGistOp, TextOps, Tid, TidFilter, TrigramOps, ilike_query, like_query, range_query,
    regex_query, render_index_report, similar_to_query, spgist_query, text_trigrams,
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
    assert!(!wal.records().is_empty());
    index.check().unwrap();
}

fn corrupt_block(store: &mut crate::store::Store, block: u32) {
    let mut page = store.read(block).unwrap();
    page.as_bytes_mut()[120] ^= 0xFF;
    store.file.write_block(block, &page).unwrap();
}

fn replay_btree_wal(wal_dir: &std::path::Path, index: &mut BTreeIndex) {
    let mut reader =
        WalReader::open(wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    while let Some(record) = reader.next_record().unwrap() {
        let mut redo = BTreeRedo { index };
        redo.redo(&record).unwrap();
    }
}

fn btree_contents(index: &mut BTreeIndex) -> BTreeMap<Vec<u8>, BTreeSet<u64>> {
    let end = vec![0xFFu8; MAX_KEY_SIZE];
    let mut contents: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    for (key, tid) in index
        .range(&[], &end)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    {
        contents.entry(key).or_default().insert(tid.raw());
    }
    contents
}

#[test]
fn btree_wal_replays_after_crash() {
    let dir = TempDir::new("btree_wal_crash");
    let path = dir.join("idx");
    let backup = dir.join("backup");
    let wal_dir = dir.join("wal");
    let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
    std::fs::copy(&path, &backup).unwrap();
    let writer = WalWriter::create(&wal_dir, WalConfig::default()).unwrap();
    index.attach_wal(writer);

    let mut oracle: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    let mut rng = Rng::new(0xB7EE_0001_1234_5678);
    for _ in 0..120 {
        let key = key(rng.below(40) as u32);
        let tid = rng.below(6);
        if rng.below(4) == 0 {
            let expected = oracle.get_mut(&key).is_some_and(|set| set.remove(&tid));
            if oracle.get(&key).is_some_and(BTreeSet::is_empty) {
                oracle.remove(&key);
            }
            assert_eq!(index.delete(&key, Tid::new(tid)).unwrap(), expected);
        } else {
            let expected = !oracle.get(&key).is_some_and(|set| set.contains(&tid));
            assert_eq!(index.insert(&key, Tid::new(tid)).unwrap(), expected);
            oracle.entry(key).or_default().insert(tid);
        }
    }
    index.flush_wal().unwrap();
    drop(index);

    std::fs::copy(&backup, &path).unwrap();
    let mut index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    replay_btree_wal(&wal_dir, &mut index);
    assert_eq!(btree_contents(&mut index), oracle);
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn btree_wal_replay_is_idempotent() {
    let dir = TempDir::new("btree_wal_idempotent");
    let path = dir.join("idx");
    let wal_dir = dir.join("wal");
    let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
    let writer = WalWriter::create(&wal_dir, WalConfig::default()).unwrap();
    index.attach_wal(writer);
    for number in 0..30u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    index.flush_wal().unwrap();
    let before = btree_contents(&mut index);
    drop(index);

    let mut index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    replay_btree_wal(&wal_dir, &mut index);
    let once = btree_contents(&mut index);
    replay_btree_wal(&wal_dir, &mut index);
    let twice = btree_contents(&mut index);
    assert_eq!(once, before);
    assert_eq!(twice, before);
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn btree_wal_records_include_new_root() {
    let dir = TempDir::new("btree_wal_new_root");
    let path = dir.join("idx");
    let wal_dir = dir.join("wal");
    let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
    let writer = WalWriter::create(&wal_dir, WalConfig::default()).unwrap();
    index.attach_wal(writer);
    for number in 0..150u32 {
        index
            .insert(&large_key(number, 300), Tid::new(u64::from(number)))
            .unwrap();
    }
    index.flush_wal().unwrap();
    drop(index);
    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    let mut saw_new_root = false;
    let mut saw_split = false;
    while let Some(record) = reader.next_record().unwrap() {
        saw_new_root |= record.info == crate::btree_wal::BTreeWalOp::NewRoot.as_u8();
        saw_split |= record.info == crate::btree_wal::BTreeWalOp::Split.as_u8();
    }
    assert!(saw_split);
    assert!(saw_new_root);
}

#[test]
fn btree_vacuum_merges_underfull_pages() {
    let (_dir, mut index) = new_index("vacuum_merge", false);
    for number in 0..1000u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let before = leaf_blocks(&mut index).len();
    let dead: BTreeSet<u64> = (0..1000u64).filter(|tid| tid % 50 != 0).collect();
    index.vacuum(&dead).unwrap();
    let after = leaf_blocks(&mut index).len();
    assert!(after < before, "{after} is not below {before}");
    assert!(index.bt_index_check().is_ok());
}

#[test]
fn hash_wal_writer_replays_after_crash() {
    let dir = TempDir::new("hash_wal_writer_crash");
    let path = dir.join("hash");
    let backup = dir.join("backup");
    let wal_dir = dir.join("wal");
    let mut index = HashIndex::create(&path, false).unwrap();
    std::fs::copy(&path, &backup).unwrap();
    let writer = WalWriter::create(&wal_dir, WalConfig::default()).unwrap();
    index.attach_wal(writer);
    assert!(index.has_wal());

    let mut oracle: HashMap<Vec<u8>, BTreeSet<u64>> = HashMap::new();
    let mut rng = Rng::new(0x4841_5348_0002_0003);
    for _ in 0..200 {
        let key = key(rng.below(40) as u32);
        let tid = rng.below(8);
        if rng.below(4) == 0 {
            let expected = oracle.get_mut(&key).is_some_and(|set| set.remove(&tid));
            if oracle.get(&key).is_some_and(BTreeSet::is_empty) {
                oracle.remove(&key);
            }
            assert_eq!(index.delete(&key, Tid::new(tid)).unwrap(), expected);
        } else {
            let expected = !oracle.get(&key).is_some_and(|set| set.contains(&tid));
            assert_eq!(index.insert(&key, Tid::new(tid)).unwrap(), expected);
            oracle.entry(key).or_default().insert(tid);
        }
    }
    index.flush_wal().unwrap();
    drop(index);

    std::fs::copy(&backup, &path).unwrap();
    let mut recovered = HashIndex::open(&path).unwrap();
    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    while let Some(record) = reader.next_record().unwrap() {
        let mut redo = HashRedo {
            index: &mut recovered,
        };
        redo.redo(&record).unwrap();
    }
    let mut got: HashMap<Vec<u8>, BTreeSet<u64>> = HashMap::new();
    for (key, tid) in recovered.iter().unwrap() {
        got.entry(key).or_default().insert(tid.raw());
    }
    assert_eq!(got, oracle);
    recovered.check().unwrap();
}

#[test]
fn brin_summarize_incremental_matches_inserts() {
    let entries: Vec<(u32, Option<Vec<u8>>)> = (0..250u32)
        .map(|block| {
            if block % 11 == 0 {
                (block, None)
            } else {
                (block, Some(key(block * 3)))
            }
        })
        .collect();
    let (_inc_dir, mut incremental) = new_brin("brin_incremental", 16);
    for (block, value) in &entries[..100] {
        match value {
            Some(value) => {
                incremental.insert_value(*block, value).unwrap();
            }
            None => {
                incremental.insert_null(*block).unwrap();
            }
        }
    }
    incremental.summarize_incremental(&entries[100..]).unwrap();
    let (_all_dir, mut all) = new_brin("brin_incremental_all", 16);
    for (block, value) in &entries {
        match value {
            Some(value) => {
                all.insert_value(*block, value).unwrap();
            }
            None => {
                all.insert_null(*block).unwrap();
            }
        }
    }
    assert_eq!(incremental.range_count(), all.range_count());
    assert_eq!(incremental.len(), all.len());
    for range in 0..all.range_count() {
        assert_eq!(
            incremental.summary(range).unwrap(),
            all.summary(range).unwrap()
        );
    }
    incremental.check().unwrap();
}

#[test]
fn minmax_multi_has_no_false_negatives() {
    let values: Vec<Option<&[u8]>> = vec![
        Some(b"apple"),
        Some(b"apricot"),
        Some(b"banana"),
        Some(b"cherry"),
        Some(b"zucchini"),
        None,
    ];
    let summary = MinMaxMulti.summarize(&values);
    for value in values.iter().flatten() {
        assert!(MinMaxMulti.consistent(&summary, value), "lost {value:?}");
    }
    assert!(!MinMaxMulti.consistent(&summary, b"aardvark"));
    assert_eq!(summary.nulls(), 1);
    assert!(
        summary
            .ranges()
            .windows(2)
            .all(|pair| pair[0].1 < pair[1].0)
    );
}

#[test]
fn minmax_multi_keeps_clusters_separate() {
    let values: Vec<Option<&[u8]>> = vec![
        Some(b"a1"),
        Some(b"a2"),
        Some(b"a3"),
        Some(b"z1"),
        Some(b"z2"),
    ];
    let summary = MinMaxMulti.summarize(&values);
    assert_eq!(summary.ranges().len(), 2);
    assert_eq!(summary.ranges()[0], (b"a1".to_vec(), b"a3".to_vec()));
    assert_eq!(summary.ranges()[1], (b"z1".to_vec(), b"z2".to_vec()));
}

#[test]
fn minmax_and_inclusion_opclasses_bound_queries() {
    let values: Vec<Option<&[u8]>> = vec![Some(b"b"), Some(b"d"), None];
    let minmax = MinMax.summarize(&values);
    assert_eq!(minmax.min(), Some(b"b".as_slice()));
    assert_eq!(minmax.max(), Some(b"d".as_slice()));
    assert_eq!(minmax.nulls(), 1);
    assert!(MinMax.consistent(&minmax, b"c"));
    assert!(!MinMax.consistent(&minmax, b"e"));
    let inclusion = Inclusion.summarize(&values);
    assert!(Inclusion.consistent(&inclusion, b"b"));
    assert!(!Inclusion.consistent(&inclusion, b"a"));
    assert_eq!(MinMax.name(), "minmax");
    assert_eq!(MinMaxMulti.name(), "minmax-multi");
    assert_eq!(Inclusion.name(), "inclusion");
}

#[test]
fn amcheck_hash_reports_multiple_page_errors() {
    let (_dir, mut index) = new_hash("amcheck_hash_multi", false);
    for number in 0..50u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let first = index.primary_block(0).unwrap();
    let second = index.primary_block(1).unwrap();
    corrupt_block(&mut index.store, first);
    corrupt_block(&mut index.store, second);
    let report = index.hash_check();
    assert!(report.errors.len() >= 2, "{report:?}");
}

#[test]
fn amcheck_brin_reports_multiple_page_errors() {
    let (_dir, mut index) = new_brin("amcheck_brin_multi", 8);
    for block in 0..20u32 {
        index.insert_value(block, &key(block)).unwrap();
    }
    let first = index.summary_block(0).unwrap();
    let second = index.summary_block(1).unwrap();
    corrupt_block(&mut index.store, first);
    corrupt_block(&mut index.store, second);
    let report = index.brin_check();
    assert!(report.errors.len() >= 2, "{report:?}");
}

#[test]
fn amcheck_gin_reports_multiple_page_errors() {
    let (_dir, mut index) = new_gin("amcheck_gin_multi", false);
    index.insert(&key(1), Tid::new(1)).unwrap();
    index.insert(&key(2), Tid::new(2)).unwrap();
    let first = u32::try_from(index.entries.search(&key(1)).unwrap()[0].raw()).unwrap();
    let second = u32::try_from(index.entries.search(&key(2)).unwrap()[0].raw()).unwrap();
    corrupt_block(&mut index.store, first);
    corrupt_block(&mut index.store, second);
    let report = index.gin_check();
    assert!(report.errors.len() >= 2, "{report:?}");
}

#[test]
fn amcheck_gist_reports_multiple_page_errors() {
    let (_dir, mut index) = new_gist("amcheck_gist_multi");
    for number in 0..400i32 {
        index
            .insert_key(
                &range_key(number, number + 2, true),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    let root = index.root_block();
    corrupt_block(&mut index.store, root);
    corrupt_block(&mut index.store, 2);
    let report = index.gist_check();
    assert!(report.errors.len() >= 2, "{report:?}");
}

#[test]
fn amcheck_spgist_reports_multiple_page_errors() {
    let (_dir, mut index) = new_spgist("amcheck_spgist_multi");
    for number in 0..200i32 {
        index
            .insert_key(
                &PointBoxKey::point(number % 20, number / 20),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    let root = index.root_block();
    corrupt_block(&mut index.store, root);
    corrupt_block(&mut index.store, 2);
    let report = index.spgist_check();
    assert!(report.errors.len() >= 2, "{report:?}");
}

#[test]
fn minmax_multi_caps_the_number_of_ranges() {
    let owned: Vec<Vec<u8>> = (0..200u32)
        .map(|number| format!("{:08}", number * 97).into_bytes())
        .collect();
    let values: Vec<Option<&[u8]>> = owned.iter().map(|value| Some(value.as_slice())).collect();
    let summary = MinMaxMulti.summarize(&values);
    assert!(summary.ranges().len() <= crate::MinMaxMultiSummary::MAX_RANGES);
    for value in &owned {
        assert!(MinMaxMulti.consistent(&summary, value));
    }
}

#[test]
fn btree_stats_after_inserts() {
    let (_dir, mut index) = new_index("stats_btree_insert", false);
    for number in 0..100u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.level, index.level());
    assert_eq!(stats.pages, u64::from(index.store.nblocks()));
    assert!(stats.leaf_pages >= 1);
    assert_eq!(stats.entries, 100);
    assert_eq!(stats.posting_entries, 100);
    assert!(stats.deduplicated_keys >= 1);
    assert!(stats.average_item_size > 0);
    assert!(stats.average_leaf_density > 0.0);
    assert!(stats.fill_factor_percent > 0);
    index.check().unwrap();
}

#[test]
fn btree_stats_after_deletes_and_vacuum() {
    let (_dir, mut index) = new_index("stats_btree_vacuum", false);
    for number in 0..300u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let dead: BTreeSet<u64> = (0..300u64).filter(|tid| tid % 2 == 0).collect();
    index.vacuum(&dead).unwrap();
    let stats = index.stats().unwrap();
    assert_eq!(stats.entries, index.len().unwrap());
    assert_eq!(stats.posting_entries, stats.entries);
    assert_eq!(stats.entries, 150);
    assert!(stats.leaf_pages > 0);
    assert!(stats.internal_pages + stats.leaf_pages + stats.free_pages <= stats.pages);
    index.check().unwrap();
}

#[test]
fn btree_stats_report_deduplication() {
    let (_dir, mut index) = new_index("stats_btree_dedup", false);
    for tid in 1..=10u64 {
        index.insert(b"same", Tid::new(tid)).unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.deduplicated_keys, 1);
    assert_eq!(stats.posting_entries, 10);
    assert_eq!(stats.entries, 10);
}

#[test]
fn hash_stats_describe_chains() {
    let (_dir, mut index) = new_hash("stats_hash", false);
    for number in 0..40u32 {
        index
            .insert(
                &large_key(number, MAX_KEY_SIZE),
                Tid::new(u64::from(number)),
            )
            .unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.buckets, index.bucket_count());
    assert_eq!(stats.entries, index.len());
    assert!(stats.used_buckets >= 1);
    assert!(stats.used_buckets <= stats.buckets);
    assert!(stats.overflow_pages > 0);
    assert!(stats.average_chain > 0.0);
    assert!((0.0..=1.0).contains(&stats.fill_factor));
    index.check().unwrap();
}

#[test]
fn brin_stats_count_ranges_and_pages() {
    let (_dir, mut index) = new_brin("stats_brin", 8);
    for block in 0..40u32 {
        index.insert_value(block, &key(block)).unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.ranges, index.range_count());
    assert_eq!(stats.pages_per_range, 8);
    assert_eq!(stats.values_indexed, 40);
    assert!(stats.summary_pages > 0);
    assert!(stats.revmap_pages > 0);
    index.check().unwrap();
}

#[test]
fn gin_stats_track_the_pending_list() {
    let (_dir, mut index) = new_gin("stats_gin", true);
    for number in 0..5u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.pending_entries, 5);
    assert!(stats.pending_pages > 0);
    index.gin_clean_pending_list().unwrap();
    let stats = index.stats().unwrap();
    assert_eq!(stats.pending_entries, 0);
    assert_eq!(stats.pending_pages, 0);
    assert!(stats.entry_keys > 0);
    assert!(stats.posting_pages > 0);
}

#[test]
fn gist_stats_report_depth_and_fanout() {
    let (_dir, mut index) = new_gist("stats_gist");
    for number in 0..300i32 {
        index
            .insert_key(
                &range_key(number, number + 3, true),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.pages, u64::from(index.store.nblocks()));
    assert_eq!(stats.entries, index.len());
    assert_eq!(stats.depth, index.level());
    assert!(stats.depth >= 1);
    assert!(stats.average_fanout > 0.0);
    index.check().unwrap();
}

#[test]
fn spgist_stats_report_depth_and_fanout() {
    let (_dir, mut index) = new_spgist("stats_spgist");
    for number in 0..300i32 {
        index
            .insert_key(
                &PointBoxKey::point(number % 20, number / 20),
                Tid::new(number as u64),
            )
            .unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.pages, u64::from(index.store.nblocks()));
    assert_eq!(stats.entries, index.len());
    assert_eq!(stats.depth, index.level());
    assert!(stats.depth >= 1);
    assert!(stats.average_fanout > 0.0);
    index.check().unwrap();
}

#[test]
fn bloat_estimate_uses_the_dead_fraction() {
    let (_dir, mut index) = new_index("stats_bloat", false);
    for number in 0..100u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let stats = index.stats().unwrap();
    let estimate = stats.bloat(0.25);
    assert_eq!(estimate.pages, stats.pages);
    assert_eq!(estimate.bloat_percent, 25.0);
    assert!(estimate.dead_bytes > 0);
    assert_eq!(
        estimate.live_bytes + estimate.dead_bytes,
        stats.entries * stats.average_item_size
    );
}

#[test]
fn index_report_renders_a_golden_table() {
    let reports = vec![
        IndexReport {
            name: "idx_a".into(),
            kind: IndexKind::BTree,
            pages: 3,
            entries: 10,
            bloat: BloatEstimate::new(3, 10, 20, 0.25),
        },
        IndexReport {
            name: "idx_hash".into(),
            kind: IndexKind::Hash,
            pages: 4,
            entries: 8,
            bloat: BloatEstimate::new(4, 8, 16, 0.5),
        },
    ];
    let expected = concat!(
        "name      kind   pages  entries  live_bytes  dead_bytes  bloat%\n",
        "--------  -----  -----  -------  ----------  ----------  ------\n",
        "idx_a     btree  3      10       150         50          25.0  \n",
        "idx_hash  hash   4      8        64          64          50.0  \n",
    );
    assert_eq!(render_index_report(&reports), expected);
}

#[test]
fn amcheck_hash_reports_stats_page_mismatch() {
    let (_dir, mut index) = new_hash("stats_hash_orphan", false);
    for number in 0..30u32 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let primary = index.primary_block(0).unwrap();
    let orphan = index.store.alloc().unwrap();
    let mut page = index.store.read(primary).unwrap();
    index.store.write(orphan, &mut page).unwrap();
    let report = index.hash_check();
    assert!(!report.is_ok(), "{report:?}");
}

#[test]
fn brin_stats_follow_incremental_summarize() {
    let (_dir, mut index) = new_brin("stats_brin_incremental", 8);
    index.insert_value(0, b"a").unwrap();
    let more = vec![(8u32, Some(b"b".to_vec())), (16u32, Some(b"c".to_vec()))];
    index.summarize_incremental(&more).unwrap();
    let stats = index.stats().unwrap();
    assert_eq!(stats.values_indexed, 3);
    assert_eq!(stats.ranges, 3);
    index.check().unwrap();
}

fn new_bloom(tag: &str, length: u32, cols: u32) -> (TempDir, BloomIndex) {
    let dir = TempDir::new(tag);
    let index = BloomIndex::create_with(dir.join("bloom"), length, cols).unwrap();
    (dir, index)
}

#[test]
fn bloom_empty_index() {
    let (_dir, mut index) = new_bloom("bloom_empty", 16, 2);
    assert_eq!(index.kind(), IndexKind::Bloom);
    assert!(index.is_empty());
    assert_eq!(index.len(), 0);
    assert!(
        index
            .search(&[Some(b"a")], TidFilter::all())
            .unwrap()
            .is_empty()
    );
    let stats = index.stats().unwrap();
    assert_eq!(stats.entries, 0);
    assert_eq!(stats.signature_bits, 16);
    assert_eq!(stats.columns, 2);
    index.check().unwrap();
}

#[test]
fn bloom_insert_and_search() {
    let (_dir, mut index) = new_bloom("bloom_basic", 64, 2);
    assert!(index.insert(&[b"a", b"b"], Tid::new(1)).unwrap());
    assert!(!index.insert(&[b"a", b"b"], Tid::new(1)).unwrap());
    assert!(index.insert(&[b"a", b"c"], Tid::new(2)).unwrap());
    assert_eq!(
        index
            .search(&[Some(b"a"), Some(b"b")], TidFilter::all())
            .unwrap(),
        vec![Tid::new(1)]
    );
    assert!(
        index
            .search(&[Some(b"a")], TidFilter::all())
            .unwrap()
            .contains(&Tid::new(2))
    );
    index.check().unwrap();
}

#[test]
fn bloom_multi_column_oracle_has_no_false_negatives() {
    let (_dir, mut index) = new_bloom("bloom_oracle", 64, 3);
    let mut rng = Rng::new(0xB100_0001_2345_6789);
    let mut stored: Vec<(Vec<Option<Vec<u8>>>, u64)> = Vec::new();
    for number in 0..300u64 {
        let keys: Vec<Option<Vec<u8>>> = (0..3)
            .map(|_| {
                if rng.below(5) == 0 {
                    None
                } else {
                    Some(key(rng.below(30) as u32))
                }
            })
            .collect();
        let references: Vec<Option<&[u8]>> = keys.iter().map(Option::as_deref).collect();
        index.insert_columns(&references, Tid::new(number)).unwrap();
        stored.push((keys, number));
    }
    for _ in 0..200 {
        let query: Vec<Option<Vec<u8>>> = (0..3)
            .map(|_| {
                if rng.below(5) == 0 {
                    None
                } else {
                    Some(key(rng.below(30) as u32))
                }
            })
            .collect();
        let references: Vec<Option<&[u8]>> = query.iter().map(Option::as_deref).collect();
        let expected: BTreeSet<u64> = stored
            .iter()
            .filter(|(keys, _)| {
                references
                    .iter()
                    .enumerate()
                    .all(|(column, query)| match query {
                        Some(value) => keys[column].as_deref() == Some(*value),
                        None => true,
                    })
            })
            .map(|(_, tid)| *tid)
            .collect();
        let got: BTreeSet<u64> = index
            .search(&references, TidFilter::all())
            .unwrap()
            .into_iter()
            .map(|tid| tid.raw())
            .collect();
        assert!(expected.is_subset(&got), "lost {expected:?} from {got:?}");
    }
    index.check().unwrap();
}

#[test]
fn bloom_null_query_matches_everything_for_that_column() {
    let (_dir, mut index) = new_bloom("bloom_null", 32, 2);
    index
        .insert_columns(&[None, Some(b"x")], Tid::new(1))
        .unwrap();
    index
        .insert_columns(&[Some(b"c"), Some(b"y")], Tid::new(2))
        .unwrap();
    assert_eq!(
        index.search(&[None, Some(b"x")], TidFilter::all()).unwrap(),
        vec![Tid::new(1)]
    );
    assert_eq!(
        index.search(&[None, None], TidFilter::all()).unwrap(),
        vec![Tid::new(1), Tid::new(2)]
    );
}

#[test]
fn bloom_signature_saturates_at_one_bit() {
    let (_dir, mut index) = new_bloom("bloom_saturation", 1, 1);
    for number in 0..20u64 {
        index
            .insert(&[&number.to_le_bytes()], Tid::new(number))
            .unwrap();
    }
    let matches = index
        .search(&[Some(b"anything")], TidFilter::all())
        .unwrap();
    assert_eq!(matches.len(), 20);
}

#[test]
fn bloom_delete_removes_an_entry() {
    let (_dir, mut index) = new_bloom("bloom_delete", 64, 2);
    index.insert(&[b"a", b"b"], Tid::new(1)).unwrap();
    assert!(index.delete(&[b"a", b"b"], Tid::new(1)).unwrap());
    assert!(!index.delete(&[b"a", b"b"], Tid::new(1)).unwrap());
    assert!(
        index
            .search(&[Some(b"a"), Some(b"b")], TidFilter::all())
            .unwrap()
            .is_empty()
    );
    index.check().unwrap();
}

#[test]
fn bloom_stats_report_signature_fill() {
    let (_dir, mut index) = new_bloom("bloom_stats", 32, 2);
    for number in 0..20u64 {
        index
            .insert(&[&number.to_le_bytes(), b"common"], Tid::new(number))
            .unwrap();
    }
    let stats = index.stats().unwrap();
    assert_eq!(stats.entries, 20);
    assert!(stats.data_pages >= 1);
    assert_eq!(stats.signature_bits, 32);
    assert_eq!(stats.columns, 2);
    assert!(stats.average_signature_fill > 0.0);
    assert!(stats.average_signature_fill <= 1.0);
    index.check().unwrap();
}

#[test]
fn bloom_persists_across_reopen() {
    let dir = TempDir::new("bloom_persist");
    let path = dir.join("bloom");
    {
        let mut index = BloomIndex::create_with(&path, 32, 2).unwrap();
        index.insert(&[b"a", b"b"], Tid::new(7)).unwrap();
        index.check().unwrap();
    }
    let mut index = BloomIndex::open(&path).unwrap();
    assert_eq!(index.columns(), 2);
    assert!(
        index
            .search(&[Some(b"a"), Some(b"b")], TidFilter::all())
            .unwrap()
            .contains(&Tid::new(7))
    );
    index.check().unwrap();
}

#[test]
fn bloom_check_detects_corrupted_page() {
    let (_dir, mut index) = new_bloom("bloom_corrupt", 64, 1);
    index.insert(&[b"a"], Tid::new(1)).unwrap();
    let block = index.data_head_block();
    let mut page = index.store.read(block).unwrap();
    let special = usize::from(page.special());
    page.as_bytes_mut()[special + 4] = 99;
    index.store.write(block, &mut page).unwrap();
    let report = index.bloom_check();
    assert!(!report.is_ok(), "{report:?}");
}

#[test]
fn bloom_tid_filter_restricts_results() {
    let (_dir, mut index) = new_bloom("bloom_filter", 64, 1);
    for number in 1..=10u64 {
        index.insert(&[b"same"], Tid::new(number)).unwrap();
    }
    let filtered = index
        .search(&[Some(b"same")], TidFilter::only([2, 5]))
        .unwrap();
    assert_eq!(filtered, vec![Tid::new(2), Tid::new(5)]);
}

#[test]
fn bloom_implements_the_shared_trait() {
    let (_dir, mut index) = new_bloom("bloom_trait", 64, 1);
    assert_eq!(index.kind(), IndexKind::Bloom);
    IndexAm::insert(&mut index, b"a", Tid::new(1)).unwrap();
    assert_eq!(
        IndexAm::search(&mut index, b"a").unwrap(),
        vec![Tid::new(1)]
    );
    assert!(IndexAm::delete(&mut index, b"a", Tid::new(1)).unwrap());
    IndexAm::check(&mut index).unwrap();
}

#[test]
fn bloom_create_with_allocates_every_signature_bit() {
    let (_dir, index) = new_bloom("bloom_bits", 10, 3);
    assert_eq!(index.column_bits(), &[4, 3, 3]);
    assert_eq!(index.column_bits().iter().sum::<u32>(), 10);
}

#[test]
fn bloom_false_positive_rate_is_bounded() {
    let (_dir, mut index) = new_bloom("bloom_fp", 64, 2);
    let mut rng = Rng::new(0xB100_0002_DEAD_BEEF);
    let mut inserted = BTreeSet::new();
    let mut next = 0u64;
    while inserted.len() < 500 {
        let left = key(rng.below(1000) as u32);
        let right = key(rng.below(1000) as u32);
        if inserted.insert((left.clone(), right.clone())) {
            index.insert(&[&left, &right], Tid::new(next)).unwrap();
            next += 1;
        }
    }
    let mut probes = 0u64;
    let mut positives = 0u64;
    for _ in 0..500 {
        let left = key(rng.below(1000) as u32);
        let right = key(rng.below(1000) as u32);
        if inserted.contains(&(left.clone(), right.clone())) {
            continue;
        }
        probes += 1;
        if !index
            .search(&[Some(&left), Some(&right)], TidFilter::all())
            .unwrap()
            .is_empty()
        {
            positives += 1;
        }
    }
    let rate = positives as f64 / probes as f64;
    println!("bloom false positive rate: {rate:.4}");
    assert!(rate < 0.5, "false positive rate was {rate}");
}

fn like_matches(text: &str, pattern: &str) -> bool {
    fn matches(text: &[char], pattern: &[char]) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        match pattern[0] {
            '%' => {
                matches(text, &pattern[1..]) || (!text.is_empty() && matches(&text[1..], pattern))
            }
            '_' => !text.is_empty() && matches(&text[1..], &pattern[1..]),
            literal => !text.is_empty() && text[0] == literal && matches(&text[1..], &pattern[1..]),
        }
    }
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    matches(&text, &pattern)
}

#[test]
fn trigram_extraction_pads_words() {
    let expected: BTreeSet<Vec<u8>> = ["  h", " he", "hel", "ell", "llo", "lo "]
        .into_iter()
        .map(|token| token.as_bytes().to_vec())
        .collect();
    assert_eq!(
        text_trigrams("Hello").into_iter().collect::<BTreeSet<_>>(),
        expected
    );
}

#[test]
fn trigram_extraction_is_multibyte_safe() {
    let trigrams = text_trigrams("HÉllo");
    for trigram in &trigrams {
        assert!(std::str::from_utf8(trigram).is_ok());
    }
    let set: BTreeSet<Vec<u8>> = trigrams.into_iter().collect();
    assert!(set.contains("  h".as_bytes()));
    assert!(set.contains(" hé".as_bytes()));
    assert!(set.contains("hél".as_bytes()));
    assert!(set.contains("éll".as_bytes()));
}

#[test]
fn trigram_extraction_handles_multiple_words() {
    let set: BTreeSet<Vec<u8>> = text_trigrams("foo bar").into_iter().collect();
    for token in ["  f", " fo", "foo", "oo ", "  b", " ba", "bar", "ar "] {
        assert!(set.contains(token.as_bytes()), "missing {token:?}");
    }
}

#[test]
fn like_query_for_contains_uses_plain_trigrams() {
    let query = like_query("%abc%").unwrap();
    assert_eq!(query, GinQuery::ExistsAll(vec![b"abc".to_vec()]));
}

#[test]
fn like_query_for_prefix_uses_left_padding() {
    let query = like_query("abc%").unwrap();
    let GinQuery::ExistsAll(keys) = query else {
        panic!("expected an AND query");
    };
    assert_eq!(
        keys.into_iter().collect::<BTreeSet<_>>(),
        ["  a", " ab", "abc"]
            .into_iter()
            .map(|token| token.as_bytes().to_vec())
            .collect()
    );
}

#[test]
fn like_query_for_suffix_uses_right_padding() {
    let query = like_query("%abc").unwrap();
    let GinQuery::ExistsAll(keys) = query else {
        panic!("expected an AND query");
    };
    assert_eq!(
        keys.into_iter().collect::<BTreeSet<_>>(),
        ["abc", "bc "]
            .into_iter()
            .map(|token| token.as_bytes().to_vec())
            .collect()
    );
}

#[test]
fn like_query_rejects_patterns_without_trigrams() {
    assert!(like_query("").is_none());
    assert!(like_query("%").is_none());
    assert!(like_query("%a%").is_none());
    assert!(like_query("_a_").is_none());
}

#[test]
fn ilike_query_folds_case() {
    assert_eq!(ilike_query("ABC%"), like_query("abc%"));
    assert_eq!(ilike_query("%HÉllo%"), like_query("%héllo%"));
}

#[test]
fn similar_to_and_regex_queries_pick_a_literal_run() {
    let similar = similar_to_query("%(abc)def%").unwrap();
    assert!(matches!(similar, GinQuery::ExistsAll(ref keys) if !keys.is_empty()));
    let regex = regex_query("^abc.*def$").unwrap();
    assert!(matches!(regex, GinQuery::ExistsAll(ref keys) if !keys.is_empty()));
    assert!(similar_to_query("%%%").is_none());
    assert!(regex_query(".*").is_none());
}

#[test]
fn trigram_bitmap_has_no_false_negatives_and_reduces_candidates() {
    let (_dir, mut index) = new_gin("trigram_bitmap", false);
    let words = [
        "alpha", "beta", "gamma", "delta", "hello", "héllo", "world", "abc", "xyz", "foobar",
        "abacus",
    ];
    let mut rng = Rng::new(0x7472_6967_7261_6D00);
    let mut corpus = Vec::new();
    for number in 0..200 {
        let first = words[rng.below(words.len() as u64) as usize];
        let second = words[rng.below(words.len() as u64) as usize];
        let text = format!("{first} {second} {number}");
        index
            .insert_document(&TrigramOps, text.as_bytes(), Tid::new(number))
            .unwrap();
        corpus.push(text);
    }
    for pattern in ["%abc%", "abc%", "%abc", "%hello%", "%foo bar%"] {
        let Some(query) = like_query(pattern) else {
            continue;
        };
        let bitmap = index.search_bitmap_recheck(&query).unwrap();
        assert!(bitmap.recheck());
        assert!(bitmap.len() <= corpus.len());
        for (number, text) in corpus.iter().enumerate() {
            if like_matches(text, pattern) {
                assert!(
                    bitmap.contains(Tid::new(number as u64)),
                    "{pattern:?} lost {text:?}"
                );
            }
        }
        if pattern == "%abc%" {
            assert!(bitmap.len() < corpus.len());
            let reduction = 1.0 - bitmap.len() as f64 / corpus.len() as f64;
            println!(
                "trigram candidate reduction for %abc%: {:.4} ({} of {} rows)",
                reduction,
                bitmap.len(),
                corpus.len()
            );
        }
    }
    index.check().unwrap();
}

#[test]
fn trigram_bitmap_is_case_insensitive_for_ilike() {
    let (_dir, mut index) = new_gin("trigram_ilike", false);
    let corpus = ["HELLO world", "hello there", "shellow", "goodbye"];
    for (number, text) in corpus.iter().enumerate() {
        index
            .insert_document(&TrigramOps, text.as_bytes(), Tid::new(number as u64))
            .unwrap();
    }
    let query = ilike_query("HELLO%").unwrap();
    let bitmap = index.search_bitmap_recheck(&query).unwrap();
    for (number, text) in corpus.iter().enumerate() {
        if text.to_lowercase().starts_with("hello") {
            assert!(bitmap.contains(Tid::new(number as u64)), "lost {text:?}");
        }
    }
}

#[test]
fn trigram_bitmap_handles_multibyte_matches() {
    let (_dir, mut index) = new_gin("trigram_multibyte", false);
    let corpus = ["héllo", "hello", "héllx", "world"];
    for (number, text) in corpus.iter().enumerate() {
        index
            .insert_document(&TrigramOps, text.as_bytes(), Tid::new(number as u64))
            .unwrap();
    }
    let query = like_query("%héllo%").unwrap();
    let bitmap = index.search_bitmap_recheck(&query).unwrap();
    for (number, text) in corpus.iter().enumerate() {
        if text.contains("héllo") {
            assert!(bitmap.contains(Tid::new(number as u64)), "lost {text:?}");
        }
    }
}

#[test]
fn trigram_empty_index_and_recheck_flag() {
    let (_dir, mut index) = new_gin("trigram_empty", false);
    let query = like_query("%abc%").unwrap();
    let bitmap = index.search_bitmap_recheck(&query).unwrap();
    assert!(bitmap.is_empty());
    assert!(bitmap.recheck());
    let plain = index.search_bitmap(&query).unwrap();
    assert!(!plain.recheck());
    index.check().unwrap();
}
