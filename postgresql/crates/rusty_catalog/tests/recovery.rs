//! Tests for catalog WAL redo, header repair, checkpoints and crash recovery.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::{
    BOOTSTRAP_SUPERUSER, CATALOG_RMID, CatalogError, CatalogMeta, CatalogRecord, CatalogStore,
    ObjectAddress, Oid, PG_CLASS_RELATION, PUBLIC_NAMESPACE, RelKind, SYSTEM_RELATIONS,
    encode_index_key, meta, oid_datum, system_index,
};
use rusty_index::BTreeIndex;
use rusty_wal::{ControlFile, DEFAULT_SEGMENT_SIZE, Lsn, TimelineId, WalReader};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rusty_catalog_recovery_{tag}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn copy_dir(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn wal_segment(dir: &Path) -> PathBuf {
    fs::read_dir(dir)
        .expect("WAL directory")
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 24 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                Some(entry.path())
            } else {
                None
            }
        })
        .next()
        .expect("WAL segment")
}

// ---------------------------------------------------------------------------
// Record roundtrips
// ---------------------------------------------------------------------------

#[test]
fn metadata_record_roundtrips() {
    let record = CatalogRecord::Meta {
        meta: CatalogMeta {
            generation: 7,
            next_oid: Oid::new(17_000),
            next_xid: 12,
            applied_lsn: 0,
        },
        root_oids: SYSTEM_RELATIONS
            .iter()
            .map(|relation| relation.oid)
            .collect(),
    };
    let decoded = CatalogRecord::decode(record.kind(), &record.encode()).expect("decode");
    assert_eq!(decoded, record);
}

#[test]
fn row_records_roundtrip() {
    let insert = CatalogRecord::RowInsert {
        catalog: PG_CLASS_RELATION,
        key: b"key".to_vec(),
        tuple: b"tuple".to_vec(),
    };
    assert_eq!(
        CatalogRecord::decode(insert.kind(), &insert.encode()).unwrap(),
        insert
    );
    let update = CatalogRecord::RowUpdate {
        catalog: PG_CLASS_RELATION,
        key: b"key".to_vec(),
        tuple: b"other".to_vec(),
    };
    assert_eq!(
        CatalogRecord::decode(update.kind(), &update.encode()).unwrap(),
        update
    );
    let delete = CatalogRecord::RowDelete {
        catalog: PG_CLASS_RELATION,
        key: b"key".to_vec(),
    };
    assert_eq!(
        CatalogRecord::decode(delete.kind(), &delete.encode()).unwrap(),
        delete
    );
}

#[test]
fn index_records_roundtrip() {
    let record = CatalogRecord::IndexInsert {
        index: Oid::new(2662),
        key: b"index-key".to_vec(),
        tid: 42,
    };
    assert_eq!(
        CatalogRecord::decode(record.kind(), &record.encode()).unwrap(),
        record
    );
    let delete = CatalogRecord::IndexDelete {
        index: Oid::new(2662),
        key: b"index-key".to_vec(),
        tid: 42,
    };
    assert_eq!(
        CatalogRecord::decode(delete.kind(), &delete.encode()).unwrap(),
        delete
    );
}

// ---------------------------------------------------------------------------
// WAL contents
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_writes_catalog_wal_records() {
    let root = TempRoot::new("wal_records");
    let store = CatalogStore::create(root.path()).expect("create");
    assert!(store.wal_lsn() > Lsn::ZERO);
    store.close().expect("close");

    let wal_dir = root.path().join("pg_wal").join("catalog");
    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    let mut row_records = 0;
    let mut index_records = 0;
    let mut meta_records = 0;
    while let Some(record) = reader.next_record().unwrap() {
        if record.rmid != CATALOG_RMID {
            continue;
        }
        match CatalogRecord::decode(record.info, &record.payload).unwrap() {
            CatalogRecord::RowInsert { .. } => row_records += 1,
            CatalogRecord::IndexInsert { .. } => index_records += 1,
            CatalogRecord::Meta { .. } => meta_records += 1,
            _ => {}
        }
    }
    assert!(row_records > 0);
    assert!(index_records > 0);
    assert_eq!(meta_records, 1);
}

// ---------------------------------------------------------------------------
// Redo
// ---------------------------------------------------------------------------

#[test]
fn redo_restores_lost_heap_pages() {
    let root = TempRoot::new("redo_heap");
    let backup = TempRoot::new("redo_heap_backup");
    let store = CatalogStore::create(root.path()).expect("create");
    store.close().expect("close");
    copy_dir(&root.path().join("base"), &backup.path().join("base")).unwrap();
    fs::copy(
        root.path().join("catalog.meta"),
        backup.path().join("catalog.meta"),
    )
    .unwrap();

    let mut store = CatalogStore::open(root.path()).expect("open");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "recovered_relation",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    store.close().expect("close");

    fs::remove_dir_all(root.path().join("base")).unwrap();
    copy_dir(&backup.path().join("base"), &root.path().join("base")).unwrap();
    fs::copy(
        backup.path().join("catalog.meta"),
        root.path().join("catalog.meta"),
    )
    .unwrap();

    let mut store = CatalogStore::open(root.path()).expect("recover");
    assert_eq!(
        store
            .catalog()
            .relation_by_oid(relation)
            .expect("relation recovered")
            .name,
        "recovered_relation"
    );
    assert_eq!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("index lookup"),
        vec![ObjectAddress::new(PG_CLASS_RELATION, relation)]
    );
    store.close().expect("close");
}

#[test]
fn double_replay_is_idempotent() {
    let root = TempRoot::new("double_replay");
    let store = CatalogStore::create(root.path()).expect("create");
    store.close().expect("close");

    let mut meta = meta::read_meta(root.path()).expect("header");
    meta.applied_lsn = 0;
    meta::write_meta(root.path(), &meta).expect("rewrite header");

    let store = CatalogStore::open(root.path()).expect("first replay");
    let relations = store.catalog().relations().count();
    let namespaces = store.catalog().namespaces().count();
    let types = store.catalog().types().count();
    drop(store);

    let mut meta = meta::read_meta(root.path()).expect("header");
    meta.applied_lsn = 0;
    meta::write_meta(root.path(), &meta).expect("rewrite header again");
    let store = CatalogStore::open(root.path()).expect("second replay");
    assert_eq!(store.catalog().relations().count(), relations);
    assert_eq!(store.catalog().namespaces().count(), namespaces);
    assert_eq!(store.catalog().types().count(), types);
    store.close().expect("close");
}

#[test]
fn stale_header_is_repaired_from_the_wal() {
    let root = TempRoot::new("stale_header");
    let store = CatalogStore::create(root.path()).expect("create");
    let generation = store.generation();
    store.close().expect("close");

    let mut meta = meta::read_meta(root.path()).expect("header");
    meta.generation = 0;
    meta.applied_lsn = 0;
    meta::write_meta(root.path(), &meta).expect("stale header");

    let store = CatalogStore::open(root.path()).expect("open");
    assert_eq!(store.generation(), generation);
    assert_eq!(store.catalog().namespaces().count(), 3);
    store.close().expect("close");
}

#[test]
fn header_ahead_of_wal_fails_closed() {
    let root = TempRoot::new("header_ahead");
    let store = CatalogStore::create(root.path()).expect("create");
    store.close().expect("close");

    let mut meta = meta::read_meta(root.path()).expect("header");
    meta.applied_lsn += 10_000;
    meta::write_meta(root.path(), &meta).expect("ahead header");

    let error = CatalogStore::open(root.path()).expect_err("must fail closed");
    assert!(matches!(error, CatalogError::Corrupt(_)), "{error}");
    assert!(error.to_string().contains("ahead"), "{error}");
}

#[test]
fn corrupt_wal_record_is_detected() {
    let root = TempRoot::new("corrupt_wal");
    let store = CatalogStore::create(root.path()).expect("create");
    store.close().expect("close");

    let segment = wal_segment(&root.path().join("pg_wal").join("catalog"));
    let mut bytes = fs::read(&segment).expect("read segment");
    bytes[40] ^= 0xff;
    fs::write(&segment, bytes).expect("write segment");

    let error = CatalogStore::open(root.path()).expect_err("corrupt WAL must fail");
    assert!(
        matches!(error, CatalogError::Corrupt(_) | CatalogError::Storage(_)),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Checkpoints
// ---------------------------------------------------------------------------

#[test]
fn checkpoint_records_the_redo_lsn() {
    let root = TempRoot::new("checkpoint");
    let mut store = CatalogStore::create(root.path()).expect("create");
    let checkpoint = store.checkpoint().expect("checkpoint");
    let control = ControlFile::read(store.control_path()).expect("control file");
    assert_eq!(control.redo_lsn, checkpoint.redo_lsn());
    assert_eq!(control.checkpoint_lsn, checkpoint.redo_lsn());
    assert_eq!(checkpoint.redo_lsn(), store.wal_lsn());
    assert!(checkpoint.redo_lsn() > Lsn::ZERO);
    store.close().expect("close");
}

#[test]
fn checkpoint_redo_lsn_survives_reopen() {
    let root = TempRoot::new("checkpoint_reopen");
    let mut store = CatalogStore::create(root.path()).expect("create");
    let checkpoint = store.checkpoint().expect("checkpoint");
    store.close().expect("close");

    let store = CatalogStore::open(root.path()).expect("open");
    let control = ControlFile::read(store.control_path()).expect("control file");
    assert_eq!(control.redo_lsn, checkpoint.redo_lsn());
    assert_eq!(store.catalog().relations().count(), SYSTEM_RELATIONS.len());
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Index rebuild
// ---------------------------------------------------------------------------

#[test]
fn inconsistent_index_is_rebuilt_at_boot() {
    let root = TempRoot::new("index_rebuild");
    let mut store = CatalogStore::create(root.path()).expect("create");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "index_target",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    let definition = system_index("pg_class_oid_index").expect("index definition");
    let path = store.index_path(definition.oid);
    store.close().expect("close");

    let mut index: BTreeIndex = BTreeIndex::open(&path).expect("open index");
    let key = encode_index_key(&[oid_datum(relation)]).expect("key");
    let tids = index.search(&key).expect("search");
    assert!(!tids.is_empty());
    for tid in tids {
        index.delete(&key, tid).expect("delete entry");
    }
    drop(index);

    let mut store = CatalogStore::open(root.path()).expect("rebuild");
    assert_eq!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("lookup"),
        vec![ObjectAddress::new(PG_CLASS_RELATION, relation)]
    );
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Crash
// ---------------------------------------------------------------------------

#[test]
fn crash_child_writes_then_aborts() {
    let Ok(root) = std::env::var("RUSTY_CATALOG_CRASH_ROOT") else {
        return;
    };
    if std::env::var("RUSTY_CATALOG_CRASH_CHILD").is_err() {
        return;
    }
    let mut store = CatalogStore::open(Path::new(&root)).expect("child open");
    let mut transaction = store.transaction().expect("begin");
    transaction
        .create_relation(
            PUBLIC_NAMESPACE,
            "crash_relation",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("stage relation");
    std::process::abort();
}

#[test]
fn in_progress_xid_is_aborted_after_a_crash() {
    let root = TempRoot::new("crash");
    let store = CatalogStore::create(root.path()).expect("create");
    store.close().expect("close");

    let executable = std::env::current_exe().expect("test executable");
    let status = std::process::Command::new(executable)
        .arg("--exact")
        .arg("crash_child_writes_then_aborts")
        .arg("--nocapture")
        .env("RUSTY_CATALOG_CRASH_ROOT", root.path())
        .env("RUSTY_CATALOG_CRASH_CHILD", "1")
        .status()
        .expect("spawn child");
    assert!(!status.success(), "child must abort");

    let store = CatalogStore::open(root.path()).expect("recover after crash");
    assert!(store.catalog().relation("crash_relation").is_err());
    store.close().expect("close");
}
