//! Integration-style tests for the B-tree index.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use rusty_storage::page::Page;
use rusty_storage::RelationFile;

use crate::layout::{self, PageHeader, PageKind};
use crate::{BTreeIndex, IndexError, Tid, MAX_KEY_SIZE};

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
            "rusty_index_{tag}_{}_{number}_{nanos}",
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

fn new_index(tag: &str, unique: bool) -> (TempDir, BTreeIndex) {
    let dir = TempDir::new(tag);
    let path = dir.join("idx");
    let index = BTreeIndex::create(&path, unique).unwrap();
    (dir, index)
}

fn key(number: u32) -> Vec<u8> {
    number.to_be_bytes().to_vec()
}

fn large_key(number: u32, length: usize) -> Vec<u8> {
    let mut value = number.to_be_bytes().to_vec();
    value.resize(length, 0xA5);
    value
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

fn tids(set: &BTreeSet<u64>) -> Vec<Tid> {
    set.iter().copied().map(Tid::new).collect()
}

#[test]
fn empty_index_reports_empty() {
    let (_dir, mut index) = new_index("empty", false);
    assert!(index.is_empty().unwrap());
    assert_eq!(index.len().unwrap(), 0);
    assert_eq!(index.level(), 0);
    index.check().unwrap();
}

#[test]
fn open_handles_observe_each_others_page_writes() {
    let dir = TempDir::new("shared_page_cache");
    let path = dir.join("idx");
    let mut first: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
    let mut second: BTreeIndex = BTreeIndex::open(&path).unwrap();
    first.insert(&key(1), Tid::new(11)).unwrap();

    assert!(first.search(&key(2)).unwrap().is_empty());
    let blocks_before = second.store.nblocks();
    assert!(second.insert(&key(2), Tid::new(22)).unwrap());
    assert_eq!(second.store.nblocks(), blocks_before);
    assert_eq!(first.search(&key(2)).unwrap(), vec![Tid::new(22)]);
}

#[test]
fn empty_index_search_returns_nothing() {
    let (_dir, mut index) = new_index("empty_search", false);
    assert_eq!(index.search(b"missing").unwrap(), Vec::new());
    assert!(!index.delete(b"missing", Tid::new(1)).unwrap());
}

#[test]
fn insert_and_search_single_key() {
    let (_dir, mut index) = new_index("single", false);
    assert!(index.insert(b"alpha", Tid::new(42)).unwrap());
    assert_eq!(index.search(b"alpha").unwrap(), vec![Tid::new(42)]);
    assert_eq!(index.search(b"beta").unwrap(), Vec::new());
    assert_eq!(index.len().unwrap(), 1);
    index.check().unwrap();
}

#[test]
fn unique_index_rejects_duplicate_key() {
    let (_dir, mut index) = new_index("unique_dup", true);
    assert!(index.insert(b"k", Tid::new(1)).unwrap());
    assert!(!index.insert(b"k", Tid::new(2)).unwrap());
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(1)]);
    assert_eq!(index.len().unwrap(), 1);
    index.check().unwrap();
}

#[test]
fn non_unique_index_stores_multiple_tids() {
    let (_dir, mut index) = new_index("nonunique", false);
    for tid in [5, 1, 3] {
        assert!(index.insert(b"k", Tid::new(tid)).unwrap());
    }
    assert_eq!(
        index.search(b"k").unwrap(),
        vec![Tid::new(1), Tid::new(3), Tid::new(5)]
    );
    index.check().unwrap();
}

#[test]
fn non_unique_index_rejects_exact_duplicate() {
    let (_dir, mut index) = new_index("exact_dup", false);
    assert!(index.insert(b"k", Tid::new(7)).unwrap());
    assert!(!index.insert(b"k", Tid::new(7)).unwrap());
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(7)]);
}

#[test]
fn search_missing_key_returns_empty() {
    let (_dir, mut index) = new_index("missing", false);
    for number in 0..100 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    assert_eq!(index.search(&key(1000)).unwrap(), Vec::new());
}

#[test]
fn delete_removes_matching_entry() {
    let (_dir, mut index) = new_index("delete", false);
    index.insert(b"a", Tid::new(1)).unwrap();
    index.insert(b"b", Tid::new(2)).unwrap();
    assert!(index.delete(b"a", Tid::new(1)).unwrap());
    assert_eq!(index.search(b"a").unwrap(), Vec::new());
    assert_eq!(index.search(b"b").unwrap(), vec![Tid::new(2)]);
    assert_eq!(index.len().unwrap(), 1);
    index.check().unwrap();
}

#[test]
fn delete_missing_key_returns_false() {
    let (_dir, mut index) = new_index("delete_missing", false);
    assert!(!index.delete(b"nope", Tid::new(1)).unwrap());
    index.insert(b"yes", Tid::new(1)).unwrap();
    assert!(!index.delete(b"yes", Tid::new(2)).unwrap());
    assert_eq!(index.search(b"yes").unwrap(), vec![Tid::new(1)]);
}

#[test]
fn delete_non_unique_requires_matching_tid() {
    let (_dir, mut index) = new_index("delete_tid", false);
    index.insert(b"k", Tid::new(1)).unwrap();
    index.insert(b"k", Tid::new(2)).unwrap();
    assert!(!index.delete(b"k", Tid::new(9)).unwrap());
    assert!(index.delete(b"k", Tid::new(2)).unwrap());
    assert_eq!(index.search(b"k").unwrap(), vec![Tid::new(1)]);
}

#[test]
fn range_scan_within_one_leaf() {
    let (_dir, mut index) = new_index("range_one", false);
    for number in 0..20 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let got: Vec<(Vec<u8>, Tid)> = index
        .range(&key(5), &key(9))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let expected: Vec<(Vec<u8>, Tid)> = (5..=9)
        .map(|number| (key(number), Tid::new(u64::from(number))))
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn range_scan_across_many_leaves() {
    let (_dir, mut index) = new_index("range_many", false);
    for number in 0..2000 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    assert!(index.level() >= 1);
    let got: Vec<(Vec<u8>, Tid)> = index
        .range(&key(100), &key(1900))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(got.len(), 1801);
    for (offset, (scanned, tid)) in got.iter().enumerate() {
        assert_eq!(*scanned, key(100 + offset as u32));
        assert_eq!(*tid, Tid::new(100 + offset as u64));
    }
    index.check().unwrap();
}

#[test]
fn range_is_inclusive_on_both_bounds() {
    let (_dir, mut index) = new_index("range_inclusive", false);
    for number in [1, 2, 3, 4, 5] {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let got: Vec<Tid> = index
        .range(&key(2), &key(4))
        .unwrap()
        .map(|entry| entry.unwrap().1)
        .collect();
    assert_eq!(got, vec![Tid::new(2), Tid::new(3), Tid::new(4)]);
}

#[test]
fn range_with_inverted_bounds_is_empty() {
    let (_dir, mut index) = new_index("range_inverted", false);
    for number in 0..50 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let got: Vec<_> = index
        .range(&key(40), &key(10))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(got.is_empty());
}

#[test]
fn root_split_increases_level() {
    let (_dir, mut index) = new_index("root_split", false);
    assert_eq!(index.level(), 0);
    for number in 0..300 {
        index
            .insert(&large_key(number, 100), Tid::new(u64::from(number)))
            .unwrap();
    }
    assert!(index.level() >= 1);
    index.check().unwrap();
}

#[test]
fn large_keys_force_internal_split() {
    let (_dir, mut index) = new_index("internal_split", false);
    let length = MAX_KEY_SIZE;
    for number in 0..30 {
        index
            .insert(&large_key(number, length), Tid::new(u64::from(number)))
            .unwrap();
    }
    assert!(index.level() >= 2, "level was {}", index.level());
    for number in 0..30 {
        assert_eq!(
            index.search(&large_key(number, length)).unwrap(),
            vec![Tid::new(u64::from(number))]
        );
    }
    index.check().unwrap();
}

#[test]
fn random_inserts_match_btreemap() {
    let (_dir, mut index) = new_index("random_inserts", false);
    let mut oracle: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    let mut rng = Rng::new(0x1234_5678_9ABC_DEF0);
    for _ in 0..4000 {
        let key = key(rng.below(1000) as u32);
        let tid = rng.below(5);
        let expected = !oracle.get(&key).is_some_and(|set| set.contains(&tid));
        assert_eq!(index.insert(&key, Tid::new(tid)).unwrap(), expected);
        oracle.entry(key).or_default().insert(tid);
    }
    for number in 0..1000u32 {
        let expected = oracle.get(&key(number)).map(tids).unwrap_or_default();
        assert_eq!(index.search(&key(number)).unwrap(), expected);
    }
    assert_eq!(
        index.len().unwrap(),
        oracle.values().map(BTreeSet::len).sum::<usize>() as u64
    );
    index.check().unwrap();
}

#[test]
fn random_deletes_match_btreemap() {
    let (_dir, mut index) = new_index("random_deletes", false);
    let mut oracle: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    let mut rng = Rng::new(0x0BAD_C0DE_DEAD_BEEF);
    for _ in 0..2000 {
        let key = key(rng.below(400) as u32);
        let tid = rng.below(4);
        index.insert(&key, Tid::new(tid)).unwrap();
        oracle.entry(key).or_default().insert(tid);
    }
    let mut pairs: Vec<(Vec<u8>, u64)> = oracle
        .iter()
        .flat_map(|(key, set)| set.iter().map(move |tid| (key.clone(), *tid)))
        .collect();
    for position in (1..pairs.len()).rev() {
        let swap = rng.below(position as u64 + 1) as usize;
        pairs.swap(position, swap);
    }
    for (key, tid) in pairs {
        assert!(index.delete(&key, Tid::new(tid)).unwrap());
        let set = oracle.get_mut(&key).unwrap();
        set.remove(&tid);
        if set.is_empty() {
            oracle.remove(&key);
        }
    }
    assert!(index.is_empty().unwrap());
    for number in 0..400u32 {
        let expected = oracle.get(&key(number)).map(tids).unwrap_or_default();
        assert_eq!(index.search(&key(number)).unwrap(), expected);
    }
    index.check().unwrap();
}

#[test]
fn random_mixed_operations_match_btreemap() {
    let (_dir, mut index) = new_index("random_mixed", false);
    let mut oracle: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    let mut rng = Rng::new(0xFEED_FACE_CAFE_BABE);
    for _ in 0..3000 {
        let key = key(rng.below(500) as u32);
        let tid = rng.below(8);
        if rng.below(3) == 0 {
            let expected = oracle.get_mut(&key).is_some_and(|set| set.remove(&tid));
            assert_eq!(index.delete(&key, Tid::new(tid)).unwrap(), expected);
            if oracle.get(&key).is_some_and(BTreeSet::is_empty) {
                oracle.remove(&key);
            }
        } else {
            let expected = !oracle.get(&key).is_some_and(|set| set.contains(&tid));
            assert_eq!(index.insert(&key, Tid::new(tid)).unwrap(), expected);
            oracle.entry(key).or_default().insert(tid);
        }
    }
    for number in 0..520u32 {
        let expected = oracle.get(&key(number)).map(tids).unwrap_or_default();
        assert_eq!(index.search(&key(number)).unwrap(), expected);
    }
    for (start, end) in [(0u32, 10u32), (100, 300), (499, 600), (0, 999)] {
        let expected: Vec<(Vec<u8>, Tid)> = oracle
            .range(key(start)..=key(end))
            .flat_map(|(k, set)| set.iter().map(move |tid| (k.clone(), Tid::new(*tid))))
            .collect();
        let got: Vec<(Vec<u8>, Tid)> = index
            .range(&key(start), &key(end))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(got, expected);
    }
    index.check().unwrap();
}

#[test]
fn bulk_build_matches_incremental() {
    let entries: Vec<(Vec<u8>, Tid)> = (0..800u32)
        .flat_map(|number| {
            (0..3u64).map(move |offset| (key(number), Tid::new(u64::from(number) * 3 + offset)))
        })
        .collect();
    let (_bulk_dir, mut bulk) = new_index("bulk", false);
    bulk.bulk_build(&entries).unwrap();
    let (_inc_dir, mut incremental) = new_index("incremental", false);
    for (key, tid) in &entries {
        incremental.insert(key, *tid).unwrap();
    }
    assert_eq!(bulk.len().unwrap(), incremental.len().unwrap());
    for number in 0..800u32 {
        assert_eq!(
            bulk.search(&key(number)).unwrap(),
            incremental.search(&key(number)).unwrap()
        );
    }
    let bulk_range: Vec<_> = bulk
        .range(&key(100), &key(700))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let incremental_range: Vec<_> = incremental
        .range(&key(100), &key(700))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(bulk_range, incremental_range);
    bulk.check().unwrap();
    incremental.check().unwrap();
}

#[test]
fn insert_batch_matches_incremental_results_and_order() {
    let (_batch_dir, mut batch_index) = new_index("insert_batch", false);
    let (_incremental_dir, mut incremental) = new_index("insert_batch_reference", false);
    for number in 0..100u32 {
        let item = (key(number), Tid::new(u64::from(number)));
        assert!(batch_index.insert(&item.0, item.1).unwrap());
        assert!(incremental.insert(&item.0, item.1).unwrap());
    }

    let entries = vec![
        (key(20), Tid::new(20)),
        (key(20), Tid::new(1_000)),
        (key(20), Tid::new(1_000)),
        (key(5), Tid::new(5_000)),
        (key(200), Tid::new(200)),
    ];
    let batch_results = batch_index.insert_batch(&entries).unwrap();
    let incremental_results = entries
        .iter()
        .map(|(key, tid)| incremental.insert(key, *tid).unwrap())
        .collect::<Vec<_>>();

    assert_eq!(batch_results, incremental_results);
    for number in 0..=200u32 {
        assert_eq!(
            batch_index.search(&key(number)).unwrap(),
            incremental.search(&key(number)).unwrap()
        );
    }
    let batch_range: Vec<_> = batch_index
        .range(&key(10), &key(30))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let incremental_range: Vec<_> = incremental
        .range(&key(10), &key(30))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(batch_range, incremental_range);
    batch_index.check().unwrap();
}

#[test]
fn insert_batch_updates_internal_separators_without_splitting() {
    let (_dir, mut index) = new_index("insert_batch_internal", false);
    for number in (0..80u32).step_by(2) {
        assert!(index
            .insert(&large_key(number, 300), Tid::new(u64::from(number)))
            .unwrap());
    }
    assert!(index.level() > 0);
    let entries: Vec<_> = [3u32, 5, 73, 79]
        .into_iter()
        .map(|number| (large_key(number, 300), Tid::new(u64::from(number))))
        .collect();
    assert_eq!(index.insert_batch(&entries).unwrap(), vec![true; 4]);
    for number in 0..80u32 {
        let found = index.search(&large_key(number, 300)).unwrap();
        if number % 2 == 0 || matches!(number, 3 | 5 | 73 | 79) {
            assert_eq!(found, vec![Tid::new(u64::from(number))]);
        } else {
            assert!(found.is_empty(), "unexpected entry at {number}");
        }
    }
    index.check().unwrap();
}

#[test]
fn unique_insert_batch_preserves_existing_and_in_batch_conflicts() {
    let (_dir, mut index) = new_index("unique_insert_batch", true);
    assert!(index.insert(&key(1), Tid::new(1)).unwrap());
    let entries = vec![
        (key(1), Tid::new(2)),
        (key(2), Tid::new(2)),
        (key(2), Tid::new(3)),
        (key(3), Tid::new(3)),
    ];
    assert_eq!(
        index.insert_batch(&entries).unwrap(),
        vec![false, true, false, true]
    );
    assert_eq!(index.search(&key(1)).unwrap(), vec![Tid::new(1)]);
    assert_eq!(index.search(&key(2)).unwrap(), vec![Tid::new(2)]);
    assert_eq!(index.search(&key(3)).unwrap(), vec![Tid::new(3)]);
    index.check().unwrap();
}

#[test]
fn insert_batch_wal_replays_once_per_page_and_is_idempotent() {
    use crate::{BTreeRedo, BTREE_RMID};
    use rusty_wal::{
        Lsn, ResourceManager, TimelineId, WalConfig, WalReader, WalWriter, DEFAULT_SEGMENT_SIZE,
    };

    let dir = TempDir::new("insert_batch_wal");
    let path = dir.join("idx");
    let backup = dir.join("backup");
    let wal_dir = dir.join("wal");
    let mut index: BTreeIndex = BTreeIndex::create(&path, false).unwrap();
    std::fs::copy(&path, &backup).unwrap();
    index.attach_wal(WalWriter::create(&wal_dir, WalConfig::default()).unwrap());
    let entries: Vec<_> = (0..100u32)
        .map(|number| (key(number), Tid::new(u64::from(number))))
        .collect();
    assert!(index
        .insert_batch(&entries)
        .unwrap()
        .iter()
        .all(|added| *added));
    index.flush_wal().unwrap();
    let expected = index
        .range(&[], &vec![u8::MAX; MAX_KEY_SIZE])
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    drop(index);

    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    let mut records = 0;
    while let Some(record) = reader.next_record().unwrap() {
        assert_eq!(record.rmid, BTREE_RMID);
        records += 1;
    }
    assert_eq!(records, 2, "one snapshot for each of the two index pages");

    std::fs::copy(&backup, &path).unwrap();
    let mut recovered: BTreeIndex = BTreeIndex::open(&path).unwrap();
    let mut redo = BTreeRedo {
        index: &mut recovered,
    };
    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    while let Some(record) = reader.next_record().unwrap() {
        redo.redo(&record).unwrap();
    }
    drop(redo);
    let once = recovered
        .range(&[], &vec![u8::MAX; MAX_KEY_SIZE])
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut redo = BTreeRedo {
        index: &mut recovered,
    };
    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    while let Some(record) = reader.next_record().unwrap() {
        redo.redo(&record).unwrap();
    }
    assert_eq!(once, expected);
    assert_eq!(
        recovered
            .range(&[], &vec![u8::MAX; MAX_KEY_SIZE])
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        expected
    );
    recovered.check().unwrap();
}

#[test]
fn insert_batch_falls_back_when_a_page_must_split() {
    let (_dir, mut index) = new_index("insert_batch_split", false);
    let entries: Vec<_> = (0..800u32)
        .map(|number| (key(number), Tid::new(u64::from(number))))
        .collect();
    assert!(index
        .insert_batch(&entries)
        .unwrap()
        .iter()
        .all(|added| *added));
    assert!(index.level() > 0);
    assert_eq!(index.len().unwrap(), entries.len() as u64);
    for (key, tid) in entries {
        assert_eq!(index.search(&key).unwrap(), vec![tid]);
    }
    index.check().unwrap();
}

#[test]
fn bulk_build_of_empty_index() {
    let (_dir, mut index) = new_index("bulk_empty", false);
    index.bulk_build(&[]).unwrap();
    assert!(index.is_empty().unwrap());
    assert_eq!(index.level(), 0);
    index.check().unwrap();
}

#[test]
fn bulk_build_rejects_unsorted_input() {
    let (_dir, mut index) = new_index("bulk_unsorted", false);
    index.insert(&key(7), Tid::new(7)).unwrap();
    let entries = vec![(key(2), Tid::new(2)), (key(1), Tid::new(1))];
    assert!(matches!(
        index.bulk_build(&entries),
        Err(IndexError::Corrupt(_))
    ));
    // Validation happens before the rebuild, so existing data survives.
    assert_eq!(index.search(&key(7)).unwrap(), vec![Tid::new(7)]);
}

#[test]
fn bulk_build_rejects_duplicate_keys_in_unique_index() {
    let (_dir, mut index) = new_index("bulk_dup", true);
    let entries = vec![(key(1), Tid::new(1)), (key(1), Tid::new(2))];
    assert!(matches!(
        index.bulk_build(&entries),
        Err(IndexError::Duplicate)
    ));
}

#[test]
fn persistence_across_reopen() {
    let dir = TempDir::new("persist");
    let path = dir.join("idx");
    let expected: Vec<(Vec<u8>, Tid)> = (0..500u32)
        .map(|number| (key(number), Tid::new(u64::from(number))))
        .collect();
    {
        let mut index: BTreeIndex = BTreeIndex::create(&path, true).unwrap();
        for (key, tid) in &expected {
            index.insert(key, *tid).unwrap();
        }
        index.check().unwrap();
    }
    let mut index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    assert!(index.is_unique());
    for (key, tid) in &expected {
        assert_eq!(index.search(key).unwrap(), vec![*tid]);
    }
    index.check().unwrap();
}

#[test]
fn reopen_restores_unique_flag() {
    let dir = TempDir::new("reopen_unique");
    let path = dir.join("idx");
    {
        let _index: BTreeIndex = BTreeIndex::create(&path, true).unwrap();
    }
    let index: BTreeIndex = BTreeIndex::open(&path).unwrap();
    assert!(index.is_unique());
    drop(index);

    let other = dir.join("other");
    {
        let _index: BTreeIndex = BTreeIndex::create(&other, false).unwrap();
    }
    let index: BTreeIndex = BTreeIndex::open(&other).unwrap();
    assert!(!index.is_unique());
}

#[test]
fn check_accepts_a_healthy_index() {
    let (_dir, mut index) = new_index("check_ok", false);
    for number in 0..1000 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    for number in (0..1000).step_by(3) {
        index
            .delete(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    index.check().unwrap();
}

#[test]
fn check_detects_corrupted_page_checksum() {
    let (_dir, mut index) = new_index("check_checksum", false);
    for number in 0..10 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let block = index.meta.root;
    let mut page = index.store.read(block).unwrap();
    page.as_bytes_mut()[120] ^= 0xFF;
    index.store.file.write_block(block, &page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn check_detects_unreachable_leaf() {
    let (_dir, mut index) = new_index("check_orphan", false);
    for number in 0..200 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    let block = index.store.alloc().unwrap();
    let mut page = Page::new();
    layout::init_empty(&mut page, &PageHeader::new(PageKind::Leaf, 0)).unwrap();
    index.store.write(block, &mut page).unwrap();
    assert!(matches!(index.check(), Err(IndexError::Corrupt(_))));
}

#[test]
fn max_key_size_is_accepted() {
    let (_dir, mut index) = new_index("max_key", false);
    let key = vec![0xAB; MAX_KEY_SIZE];
    assert!(index.insert(&key, Tid::new(1)).unwrap());
    assert_eq!(index.search(&key).unwrap(), vec![Tid::new(1)]);
    index.check().unwrap();
}

#[test]
fn oversized_key_is_rejected() {
    let (_dir, mut index) = new_index("too_large", false);
    let key = vec![0u8; MAX_KEY_SIZE + 1];
    assert!(matches!(
        index.insert(&key, Tid::new(1)),
        Err(IndexError::KeyTooLarge { len, max })
            if len == MAX_KEY_SIZE + 1 && max == MAX_KEY_SIZE
    ));
    assert!(matches!(
        index.search(&key),
        Err(IndexError::KeyTooLarge { .. })
    ));
    assert!(matches!(
        index.delete(&key, Tid::new(1)),
        Err(IndexError::KeyTooLarge { .. })
    ));
    assert!(matches!(
        index.range(&key, &key),
        Err(IndexError::KeyTooLarge { .. })
    ));
}

#[test]
fn empty_key_is_supported() {
    let (_dir, mut index) = new_index("empty_key", false);
    assert!(index.insert(b"", Tid::new(3)).unwrap());
    assert!(index.insert(b"", Tid::new(1)).unwrap());
    assert_eq!(index.search(b"").unwrap(), vec![Tid::new(1), Tid::new(3)]);
    let range: Vec<_> = index
        .range(b"", b"")
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        range,
        vec![(Vec::new(), Tid::new(1)), (Vec::new(), Tid::new(3))]
    );
}

#[test]
fn len_counts_all_entries() {
    let (_dir, mut index) = new_index("len", false);
    for number in 0..300 {
        index.insert(&key(number), Tid::new(1)).unwrap();
        index.insert(&key(number), Tid::new(2)).unwrap();
    }
    assert_eq!(index.len().unwrap(), 600);
    assert!(!index.is_empty().unwrap());
}

#[test]
fn deleting_everything_leaves_a_valid_empty_index() {
    let (_dir, mut index) = new_index("delete_all", false);
    for number in 0..300 {
        index
            .insert(&key(number), Tid::new(u64::from(number)))
            .unwrap();
    }
    for number in 0..300 {
        assert!(index
            .delete(&key(number), Tid::new(u64::from(number)))
            .unwrap());
    }
    assert_eq!(index.len().unwrap(), 0);
    assert_eq!(index.level(), 0);
    assert_eq!(index.search(&key(1)).unwrap(), Vec::new());
    index.check().unwrap();
}

#[test]
fn duplicate_keys_are_returned_by_range() {
    let (_dir, mut index) = new_index("range_dups", false);
    for tid in [5, 1, 3] {
        index.insert(b"dup", Tid::new(tid)).unwrap();
    }
    index.insert(b"other", Tid::new(9)).unwrap();
    let got: Vec<Tid> = index
        .range(b"dup", b"dup")
        .unwrap()
        .map(|entry| entry.unwrap().1)
        .collect();
    assert_eq!(got, vec![Tid::new(1), Tid::new(3), Tid::new(5)]);
}

#[test]
fn open_rejects_a_non_index_file() {
    let dir = TempDir::new("bad_open");
    let path = dir.join("idx");
    {
        let mut relation = RelationFile::create(&path).unwrap();
        relation.extend_to(1).unwrap();
        relation.write_block(0, &Page::new()).unwrap();
    }
    assert!(matches!(
        BTreeIndex::<crate::OrdComparator>::open(&path),
        Err(IndexError::Corrupt(_))
    ));
}
