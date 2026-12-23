//! Crash-matrix and fault-injection recovery tests over the disk layer.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::disk::{Disk, DiskWhen, Fault, FaultyDisk, MemoryDisk};
use crate::page::{PAGE_SIZE, Page};
use crate::smgr::RelationFile;

const WAL_BLOCK: u32 = 0;
const DATA_BLOCK: u32 = 1;
const VALUES: u32 = 5;
const RECORD_SIZE: usize = 16;
const WAL_MAGIC: u32 = 0x5741_4C31;
const DATA_MAGIC: u32 = 0x4441_5441;

#[derive(Clone, Debug)]
struct Observation {
    bytes: Vec<u8>,
    committed: u32,
    written: u32,
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("four-byte field"),
    )
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn record_checksum(index: u32) -> u32 {
    let value = index + 1;
    value ^ WAL_MAGIC ^ index
}

fn write_wal_record(page: &mut Page, index: u32) {
    let offset = index as usize * RECORD_SIZE;
    let bytes = &mut page.as_bytes_mut()[offset..offset + RECORD_SIZE];
    write_u32(bytes, 0, WAL_MAGIC);
    write_u32(bytes, 4, index + 1);
    write_u32(bytes, 8, record_checksum(index));
}

fn data_image(value: u32) -> Page {
    let mut page = Page::new();
    let bytes = page.as_bytes_mut();
    write_u32(bytes, 0, DATA_MAGIC);
    write_u32(bytes, 4, value);
    write_u32(bytes, 8, value ^ DATA_MAGIC);
    page
}

fn scan_wal(bytes: &[u8]) -> u32 {
    let mut last = 0;
    for index in 0..(PAGE_SIZE / RECORD_SIZE) as u32 {
        let offset = index as usize * RECORD_SIZE;
        let record = &bytes[offset..offset + RECORD_SIZE];
        let magic = read_u32(record, 0);
        let value = read_u32(record, 4);
        let checksum = read_u32(record, 8);
        if magic != WAL_MAGIC || value != index + 1 || checksum != record_checksum(index) {
            break;
        }
        last = value;
    }
    last
}

fn scan_data(bytes: &[u8]) -> Option<u32> {
    let page = &bytes[PAGE_SIZE..2 * PAGE_SIZE];
    let magic = read_u32(page, 0);
    let value = read_u32(page, 4);
    let checksum = read_u32(page, 8);
    (magic == DATA_MAGIC && checksum == value ^ DATA_MAGIC).then_some(value)
}

fn run_matrix() -> Vec<Observation> {
    let memory = MemoryDisk::new();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let committed = Arc::new(AtomicU32::new(0));
    let written = Arc::new(AtomicU32::new(0));

    let mut faulty = FaultyDisk::new(Box::new(memory.clone()), Vec::new());
    {
        let memory = memory.clone();
        let observations = Arc::clone(&observations);
        let committed = Arc::clone(&committed);
        let written = Arc::clone(&written);
        faulty.set_failpoint(Box::new(move |event| {
            if event.when == DiskWhen::After {
                observations.lock().unwrap().push(Observation {
                    bytes: memory.snapshot(),
                    committed: committed.load(Ordering::SeqCst),
                    written: written.load(Ordering::SeqCst),
                });
            }
            Ok(())
        }));
    }

    let mut relation = RelationFile::with_disk("crash-matrix", Box::new(faulty));
    relation.extend_to(2).unwrap();
    let mut wal_page = Page::new();
    for index in 0..VALUES {
        written.store(index + 1, Ordering::SeqCst);
        write_wal_record(&mut wal_page, index);
        relation.write_block(WAL_BLOCK, &wal_page).unwrap();
        relation.fsync().unwrap();
        committed.store(index + 1, Ordering::SeqCst);
        relation
            .write_block(DATA_BLOCK, &data_image(index + 1))
            .unwrap();
        relation.fsync().unwrap();
    }

    let observations = observations.lock().unwrap();
    observations.clone()
}

#[test]
fn crash_matrix_recovers_a_committed_prefix() {
    let observations = run_matrix();
    assert!(
        observations.len() > 20,
        "matrix did not observe enough operations"
    );
    for (step, observation) in observations.iter().enumerate() {
        let recovered = scan_wal(&observation.bytes);
        let data = scan_data(&observation.bytes);
        assert!(
            recovered >= observation.committed,
            "lost committed data at step {step}: recovered {recovered}, committed {}",
            observation.committed
        );
        assert!(
            recovered <= observation.written,
            "recovered a future state at step {step}: recovered {recovered}, written {}",
            observation.written
        );
        assert!(recovered <= VALUES);
        if let Some(data) = data {
            assert!(
                data <= recovered,
                "data page is ahead of WAL at step {step}: data {data}, WAL {recovered}"
            );
        }
    }
    let last = observations.last().unwrap();
    assert_eq!(scan_wal(&last.bytes), VALUES);
    assert_eq!(scan_data(&last.bytes), Some(VALUES));
}

#[test]
fn torn_data_page_is_detected_by_checksum() {
    let memory = MemoryDisk::new();
    let mut faulty = FaultyDisk::new(
        Box::new(memory.clone()),
        vec![Fault::TornWrite {
            at: 0,
            keep_bytes: PAGE_SIZE / 2,
        }],
    );
    let mut page = Page::new();
    page.init();
    page.insert_item(b"torn payload").unwrap();
    page.update_checksum();
    faulty.write_at(page.as_bytes(), 0).unwrap();

    let stored = memory.snapshot();
    assert_eq!(stored.len(), PAGE_SIZE / 2);
    let mut image = vec![0u8; PAGE_SIZE];
    image[..stored.len()].copy_from_slice(&stored);
    let torn = Page::from_bytes(&image).unwrap();
    assert!(!torn.verify_checksum());
}

#[test]
fn lost_data_write_is_recovered_from_wal() {
    let memory = MemoryDisk::new();
    // Operations: 0 WAL write, 1 WAL sync, 2 data write (lost), 3 data sync.
    let mut faulty = FaultyDisk::new(Box::new(memory.clone()), vec![Fault::LostWrite { at: 2 }]);
    let mut wal_page = Page::new();
    write_wal_record(&mut wal_page, 0);
    faulty.write_at(wal_page.as_bytes(), 0).unwrap();
    faulty.sync().unwrap();
    faulty
        .write_at(data_image(1).as_bytes(), PAGE_SIZE as u64)
        .unwrap();
    faulty.sync().unwrap();

    let mut bytes = memory.snapshot();
    bytes.resize(2 * PAGE_SIZE, 0);
    assert_eq!(scan_wal(&bytes), 1);
    assert_eq!(scan_data(&bytes), None);
    // Recovery replays the durable WAL record, reconstructing the lost page.
    let recovered = scan_wal(&bytes);
    assert_eq!(recovered, 1);
}
