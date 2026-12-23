//! Write-ahead ordering, crash simulation, checkpoint replay and concurrency
//! stress tests for the buffer pool.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::buffer::{BufferPool, BufferTag, Checkpoint};
use crate::error::StorageError;
use crate::failpoint::{CrashFailpoint, FailpointKind};
use crate::page::Page;
use crate::test_support::RecordingWal;
use crate::wal::decode_full_page_image;

fn page_with(marker: u32) -> Page {
    let mut page = Page::new();
    page.init();
    page.set_prune_xid(marker);
    page
}

fn retry_out_of_buffers<T>(mut op: impl FnMut() -> Result<T, StorageError>) -> T {
    loop {
        match op() {
            Ok(value) => return value,
            Err(StorageError::OutOfBuffers) => std::thread::yield_now(),
            Err(err) => panic!("unexpected buffer-pool error: {err}"),
        }
    }
}

#[test]
fn registered_lsn_is_flushed_before_the_data_write() {
    let wal = Arc::new(RecordingWal::new());
    let handle = wal.handle();
    let pool = BufferPool::new(4).with_wal(handle.clone());
    let tag = BufferTag::new(1, 0);
    let id = pool.write(tag, page_with(7)).unwrap();
    let record_lsn = handle.append_record(b"heap update").unwrap();
    pool.register_dirty(tag, record_lsn).unwrap();

    let mut written = 0;
    pool.flush(|seen_tag, page| {
        assert_eq!(seen_tag, tag);
        assert!(
            wal.durable() >= record_lsn,
            "data write ran before the WAL record was durable"
        );
        assert_eq!(page.lsn(), record_lsn);
        written += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(written, 1);
    assert_eq!(wal.flushes(), vec![record_lsn]);
    assert!(!pool.is_dirty(id).unwrap());
    pool.unpin(id).unwrap();
}

#[test]
fn unregistered_lsn_fails_before_the_data_write() {
    let wal = Arc::new(RecordingWal::new());
    let pool = BufferPool::new(4).with_wal(wal.handle());
    let tag = BufferTag::new(1, 1);
    let id = pool.write(tag, page_with(8)).unwrap();
    pool.register_dirty(tag, 4096).unwrap();

    let mut called = false;
    let err = pool
        .flush(|_, _| {
            called = true;
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(err, StorageError::Wal(_)), "{err}");
    assert!(!called, "the data writer ran without a durable WAL record");
    assert!(pool.is_dirty(id).unwrap());
    pool.unpin(id).unwrap();
}

#[test]
fn full_page_image_is_logged_for_an_unregistered_dirty_page() {
    let wal = Arc::new(RecordingWal::new());
    let handle = wal.handle();
    let pool = BufferPool::new(4).with_wal(handle.clone());
    let tag = BufferTag::new(2, 5);
    let id = pool.write(tag, page_with(99)).unwrap();

    pool.flush(|_, _| Ok(())).unwrap();

    let entries = wal.entries();
    assert_eq!(entries.len(), 1);
    let (image_tag, image) = decode_full_page_image(&entries[0].payload).unwrap();
    assert_eq!(image_tag, tag);
    assert_eq!(image.prune_xid(), 99);
    assert!(wal.durable() >= entries[0].end);
    pool.unpin(id).unwrap();
}

fn crash_and_recover(kind: FailpointKind, use_checkpoint: bool) -> usize {
    let wal = Arc::new(RecordingWal::new());
    let handle = wal.handle();
    let pool = BufferPool::new(4).with_wal(handle);
    let tag = BufferTag::new(3, 2);
    let block = tag.block;
    let marker = 0xC0DE_0000 | kind as u32;
    let id = pool.write(tag, page_with(marker)).unwrap();
    pool.unpin(id).unwrap();
    pool.set_failpoint(Some(Arc::new(CrashFailpoint::new(kind))));

    // The durable relation starts empty; `pending` models writes that reached
    // the file but were not fsynced before the simulated crash.
    let durable_relation: BTreeMap<u32, u32> = BTreeMap::new();
    let mut pending = durable_relation.clone();
    let mut writer_calls = 0;

    if use_checkpoint {
        let result = pool.checkpoint(|_, page| {
            writer_calls += 1;
            pending.insert(block, page.prune_xid());
            Ok(())
        });
        assert!(
            matches!(result, Err(StorageError::Recovery(_))),
            "{result:?}"
        );
    } else {
        let result = pool.flush(|_, page| {
            writer_calls += 1;
            pending.insert(block, page.prune_xid());
            Ok(())
        });
        assert!(
            matches!(result, Err(StorageError::Recovery(_))),
            "{result:?}"
        );
    }

    // Restart: only the durable relation survives, then redo replays the WAL
    // from the checkpoint's redo LSN (zero here, since nothing was checkpointed).
    let redo_lsn = pool
        .last_checkpoint()
        .map_or(0, |checkpoint| checkpoint.redo_lsn);
    let mut recovered = durable_relation.clone();
    let before_replay = recovered.clone();
    let entries = wal.entries();
    for entry in entries {
        if entry.start < redo_lsn {
            continue;
        }
        if let Ok((tag, page)) = decode_full_page_image(&entry.payload) {
            recovered.insert(tag.block, page.prune_xid());
        }
    }
    assert_eq!(recovered.get(&block), Some(&marker));
    assert!(!before_replay.contains_key(&block));
    if kind == FailpointKind::DuringFsync {
        assert_eq!(pending.get(&block), Some(&marker));
    }
    writer_calls
}

#[test]
fn crash_between_wal_flush_and_data_write_recovers() {
    let calls = crash_and_recover(FailpointKind::AfterWalFlush, false);
    assert_eq!(calls, 0);
}

#[test]
fn crash_during_data_write_recovers() {
    let calls = crash_and_recover(FailpointKind::DuringDataWrite, false);
    assert_eq!(calls, 0);
}

#[test]
fn crash_during_fsync_recovers_from_the_checkpoint() {
    let calls = crash_and_recover(FailpointKind::DuringFsync, true);
    assert_eq!(calls, 1);
}

#[test]
fn checkpoint_flushes_everything_and_records_redo() {
    let wal = Arc::new(RecordingWal::new());
    let handle = wal.handle();
    let pool = BufferPool::new(8).with_wal(handle.clone());
    for block in 0..3 {
        let id = pool
            .write(BufferTag::new(4, block), page_with(10 + block))
            .unwrap();
        pool.unpin(id).unwrap();
    }

    let checkpoint = pool.checkpoint(|_, _| Ok(())).unwrap();
    assert_eq!(checkpoint.redo_lsn, 0);
    assert_eq!(checkpoint.flushed, 3);
    assert!(checkpoint.end_lsn > 0);
    assert!(wal.durable() >= checkpoint.end_lsn);
    assert_eq!(pool.last_checkpoint(), Some(checkpoint));

    let second = pool.checkpoint(|_, _| Ok(())).unwrap();
    assert_eq!(second.redo_lsn, checkpoint.end_lsn);
    assert_eq!(second.flushed, 0);
}

#[test]
fn checkpoint_redo_starts_at_the_durable_wal_position() {
    let wal = Arc::new(RecordingWal::new());
    let handle = wal.handle();
    let pool = BufferPool::new(4).with_wal(handle.clone());
    let record_lsn = handle.append_record(b"before checkpoint").unwrap();
    handle.flush_upto(record_lsn).unwrap();

    let checkpoint = pool.checkpoint(|_, _| Ok(())).unwrap();
    assert_eq!(checkpoint.redo_lsn, record_lsn);
    assert_eq!(checkpoint.end_lsn, record_lsn);
    assert_eq!(checkpoint.flushed, 0);
}

#[test]
fn flushing_the_same_tag_twice_keeps_the_newest_version() {
    let wal = Arc::new(RecordingWal::new());
    let pool = BufferPool::new(1).with_wal(wal.handle());
    let tag = BufferTag::new(9, 9);
    let mut observed = Vec::new();
    for marker in 1..=2 {
        let id = pool.write(tag, page_with(marker)).unwrap();
        pool.unpin(id).unwrap();
        pool.flush(|_, page| {
            observed.push(page.prune_xid());
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(observed, vec![1, 2]);
}

#[test]
fn eight_threads_mix_pins_reads_writes_and_flushes() {
    const THREADS: usize = 8;
    const TAGS_PER_THREAD: u32 = 4;
    const ITERATIONS: usize = 300;

    let pool = Arc::new(BufferPool::new(64));
    let relation = Arc::new(Mutex::new(BTreeMap::<u32, u64>::new()));
    let expected = Arc::new(Mutex::new(BTreeMap::<u32, u64>::new()));

    std::thread::scope(|scope| {
        for worker in 0..THREADS {
            let pool = Arc::clone(&pool);
            let relation = Arc::clone(&relation);
            let expected = Arc::clone(&expected);
            scope.spawn(move || {
                for step in 0..ITERATIONS {
                    let block = worker as u32 * TAGS_PER_THREAD + (step as u32 % TAGS_PER_THREAD);
                    let tag = BufferTag::new(worker as u32 + 1, block);
                    match step % 5 {
                        0 | 1 => {
                            let id = retry_out_of_buffers(|| {
                                pool.read(tag, |_| {
                                    let mut page = Page::new();
                                    page.init();
                                    Ok(page)
                                })
                            });
                            pool.pin(id).unwrap();
                            assert!(pool.pin_count(id).unwrap() >= 2);
                            let _ = pool.page(id).unwrap();
                            pool.unpin(id).unwrap();
                            pool.unpin(id).unwrap();
                        }
                        2 | 3 => {
                            let value = (worker as u64) * 1_000_000 + step as u64 + 1;
                            let id = retry_out_of_buffers(|| pool.write(tag, page_with(0)));
                            let mut page = pool.page(id).unwrap();
                            page.set_lsn(value);
                            pool.unpin(id).unwrap();
                            let id = retry_out_of_buffers(|| pool.write(tag, page.clone()));
                            pool.unpin(id).unwrap();
                            expected.lock().unwrap().insert(block, value);
                        }
                        _ => {
                            let relation = Arc::clone(&relation);
                            let _ = pool.flush(move |tag, page| {
                                relation.lock().unwrap().insert(tag.block, page.lsn());
                                Ok(())
                            });
                        }
                    }
                }
            });
        }
    });

    pool.flush(|tag, page| {
        relation.lock().unwrap().insert(tag.block, page.lsn());
        Ok(())
    })
    .unwrap();

    let relation = relation.lock().unwrap();
    let expected = expected.lock().unwrap();
    assert_eq!(relation.len(), expected.len());
    for (block, value) in expected.iter() {
        assert_eq!(
            relation.get(block),
            Some(value),
            "lost write for block {block}"
        );
    }
}

#[test]
fn empty_checkpoint_is_stable() {
    let pool = BufferPool::new(2);
    let checkpoint = pool.checkpoint(|_, _| Ok(())).unwrap();
    assert_eq!(
        checkpoint,
        Checkpoint {
            redo_lsn: 0,
            end_lsn: 0,
            flushed: 0,
        }
    );
}
