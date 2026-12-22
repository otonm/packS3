//! Committing and reading.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

mod common;

use common::{
    Do, Done, EIO, ENOSPC, batch, chunk, delete, get, key, new_store, open, options, put, put_new,
};
use std::sync::mpsc;
use std::time::Duration;
use store::{Engine, Op, Options, PutMode, Store, StoreError};
use testkit::OpKind;

const SEEDS: u64 = 100;

#[test]
fn i1_acked_put_survives_crash() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    assert_eq!(put(&mut engine, &key("a"), b"one"), Done::Stored);
    assert_eq!(put_new(&mut engine, &chunk(1), &[7; 9000]), Done::Stored);
    for seed in 0..SEEDS {
        let engine = open(&fs.crash(seed));
        assert_eq!(get(&engine, &key("a")).unwrap(), b"one");
        assert_eq!(get(&engine, &chunk(1)).unwrap(), [7; 9000]);
    }
}

#[test]
fn i1_acked_replace_and_delete_survive_crash() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"one");
    put(&mut engine, &key("b"), b"two");
    assert_eq!(put(&mut engine, &key("a"), b"new"), Done::Stored);
    assert_eq!(delete(&mut engine, &key("b")), Done::Deleted);
    assert_eq!(delete(&mut engine, &key("never existed")), Done::Deleted);
    for seed in 0..SEEDS {
        let engine = open(&fs.crash(seed));
        assert_eq!(get(&engine, &key("a")).unwrap(), b"new");
        assert_eq!(get(&engine, &key("b")), None);
    }
}

#[test]
fn i2_duplicate_in_the_same_batch_shares_the_outcome() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    let twice = || {
        vec![
            Do::PutNew(chunk(1), "x".into()),
            Do::PutNew(chunk(1), "x".into()),
        ]
    };
    fs.fail_nth(OpKind::Sync, 3, EIO); // header, floor, then the batch
    assert_eq!(batch(&mut engine, twice()), [Done::Failed, Done::Failed]);
    assert_eq!(get(&engine, &chunk(1)), None);
    assert_eq!(batch(&mut engine, twice()), [Done::Stored, Done::Exists]);
    assert_eq!(put_new(&mut engine, &chunk(1), b"x"), Done::Exists);
}

#[test]
fn i3_synced_blocks_are_never_rewritten() {
    let mut fs = new_store(1);
    let mut engine = open(&fs);
    for i in 0..60 {
        put(&mut engine, &chunk(i), &vec![i; 3000]);
        put(&mut engine, &key("meta"), &[i; 10]);
        if i % 3 == 0 {
            delete(&mut engine, &chunk(i));
        }
        if i % 25 == 0 {
            assert_eq!(fs.rewritten_blocks(), 0);
            fs = fs.process_crash();
            engine = open(&fs);
        }
    }
    engine.close();
    assert!(fs.names("segments").len() > 1);
    assert_eq!(fs.rewritten_blocks(), 0);
}

#[test]
fn i4_after_a_failed_sync_the_segment_is_abandoned() {
    for op in [OpKind::Sync, OpKind::Write] {
        let fs = new_store(1);
        let mut engine = open(&fs);
        put(&mut engine, &key("a"), b"one");
        fs.fail_nth(op, 1, EIO);
        assert_eq!(put(&mut engine, &key("b"), b"two"), Done::Failed);
        assert_eq!(get(&engine, &key("b")), None);
        assert_eq!(put(&mut engine, &key("c"), b"three"), Done::Stored);
        assert_eq!(fs.names("segments").len(), 2, "a new segment was used");
        assert_eq!(
            get(&engine, &key("a")).unwrap(),
            b"one",
            "the old one stays readable"
        );
        for engine in [open(&fs.process_crash()), open(&fs.crash(3))] {
            assert_eq!(get(&engine, &key("a")).unwrap(), b"one");
            assert_eq!(
                get(&engine, &key("b")),
                None,
                "a failed upload does not come back"
            );
            assert_eq!(get(&engine, &key("c")).unwrap(), b"three");
        }
    }
}

#[test]
fn no_space_is_retried_once_in_a_new_segment() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"one");
    fs.fail_nth(OpKind::Write, 1, ENOSPC);
    assert_eq!(put(&mut engine, &key("b"), b"two"), Done::Stored);
    assert_eq!(fs.names("segments").len(), 2);
    let engine = open(&fs.crash(1));
    assert_eq!(get(&engine, &key("b")).unwrap(), b"two");
}

#[test]
fn three_failed_batches_make_the_store_read_only() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"one");
    fs.fail_always(OpKind::Create, EIO);
    fs.fail_nth(OpKind::Write, 1, EIO);
    for i in 0..3 {
        assert!(!engine.reader().is_read_only(), "after {i}");
        assert_eq!(put(&mut engine, &key("b"), b"two"), Done::Failed);
    }
    assert!(engine.reader().is_read_only());
    assert_eq!(
        put_new(&mut engine, &chunk(1), b"one"),
        Done::Failed,
        "even if it exists"
    );
    assert_eq!(delete(&mut engine, &chunk(1)), Done::Failed);
    assert_eq!(get(&engine, &chunk(1)).unwrap(), b"one");
}

#[test]
fn a_success_resets_the_failure_count() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for _ in 0..5 {
        put(&mut engine, &key("a"), b"one");
        fs.fail_nth(OpKind::Write, 1, EIO);
        assert_eq!(put(&mut engine, &key("b"), b"two"), Done::Failed);
    }
    assert!(!engine.reader().is_read_only());
}

#[test]
fn failed_delete_log_write_moves_to_a_new_generation() {
    for op in [OpKind::Write, OpKind::Sync] {
        let fs = new_store(1);
        let mut engine = open(&fs);
        put_new(&mut engine, &chunk(1), b"one");
        let before = fs.names("deletes");
        fs.fail_nth(op, 1, EIO);
        assert_eq!(delete(&mut engine, &chunk(1)), Done::Deleted);
        let after = fs.names("deletes");
        assert_eq!(after.len(), before.len() + 1, "the old generation is kept");
        for seed in 0..SEEDS {
            assert_eq!(get(&open(&fs.crash(seed)), &chunk(1)), None);
        }
        assert_eq!(put_new(&mut engine, &chunk(1), b"one"), Done::Stored);
    }
}

#[test]
fn unwritable_delete_log_makes_the_store_read_only() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"one");
    fs.fail_nth(OpKind::Write, 1, EIO);
    fs.fail_always(OpKind::Create, EIO);
    assert_eq!(delete(&mut engine, &chunk(1)), Done::Failed);
    assert!(engine.reader().is_read_only());
    assert_eq!(get(&engine, &chunk(1)).unwrap(), b"one");
}

#[test]
fn operations_in_a_batch_take_effect_in_order() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"0");
    let todo = vec![
        Do::Put(key("a"), "1".into()),
        Do::Put(key("a"), "2".into()),
        Do::Put(key("b"), "3".into()),
        Do::Delete(vec![key("b"), key("b"), key("none")]),
        Do::PutNew(key("a"), "4".into()),
    ];
    let done = [
        Done::Stored,
        Done::Stored,
        Done::Stored,
        Done::Deleted,
        Done::Exists,
    ];
    assert_eq!(batch(&mut engine, todo), done);
    for engine in [engine, open(&fs.crash(1))] {
        assert_eq!(get(&engine, &key("a")).unwrap(), b"2");
        assert_eq!(get(&engine, &key("b")), None);
    }
}

#[test]
fn delete_then_conditional_put_in_one_batch_stores_chunk() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"old");
    let todo = vec![
        Do::Delete(vec![chunk(1)]),
        Do::PutNew(chunk(1), "new".into()),
    ];
    assert_eq!(batch(&mut engine, todo), [Done::Deleted, Done::Stored]);
    for engine in [engine, open(&fs.crash(1))] {
        assert_eq!(get(&engine, &chunk(1)).unwrap(), b"new");
    }
}

#[test]
fn empty_object_round_trips() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    assert_eq!(put(&mut engine, &key("ds/.in-use"), b""), Done::Stored);
    for engine in [engine, open(&fs.crash(1))] {
        assert_eq!(get(&engine, &key("ds/.in-use")).unwrap(), b"");
        assert_eq!(engine.reader().list("b", "", "", 10).entries[0].size, 0);
    }
}

#[test]
fn one_batch_needs_one_segment_sync() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("first"), b"");
    let before = fs.count(OpKind::Sync);
    batch(
        &mut engine,
        (0..20).map(|i| Do::PutNew(chunk(i), "x".into())).collect(),
    );
    assert_eq!(fs.count(OpKind::Sync), before + 1);
}

#[test]
fn segments_roll_by_size_and_by_count() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for i in 0..10 {
        put_new(&mut engine, &chunk(i), &vec![i; 20_000]);
    }
    let by_size = fs.names("segments").len();
    assert!((4..=6).contains(&by_size), "{by_size}");
    batch(
        &mut engine,
        (10..100)
            .map(|i| Do::PutNew(chunk(i), "x".into()))
            .collect(),
    );
    batch(
        &mut engine,
        (100..190)
            .map(|i| Do::PutNew(chunk(i), "x".into()))
            .collect(),
    );
    assert!(fs.names("segments").len() > by_size);
    let engine = open(&fs.crash(1));
    for i in 0..190 {
        assert!(get(&engine, &chunk(i)).is_some());
    }
}

/// Flips one byte in the only segment, at a distance from the start of the first record.
fn damage_first_record(fs: &testkit::SimFs, at: usize) {
    fs.damage(&format!("segments/{}", fs.names("segments")[0]), 4096 + at);
}

#[test]
fn i7_damaged_chunk_returns_stored_bytes() {
    let body = vec![7; 1000];
    // In the payload, and in the header.
    for at in [600, 21] {
        let fs = new_store(1);
        let mut engine = open(&fs);
        put_new(&mut engine, &chunk(1), &body);
        damage_first_record(&fs, at);
        let found = get(&engine, &chunk(1)).unwrap();
        let changed = found.iter().zip(&body).filter(|(a, b)| a != b).count();
        assert_eq!((found.len(), changed), (1000, usize::from(at == 600)));
        assert_eq!(engine.reader().damaged_reads(), 1);
    }
}

#[test]
fn i7_damaged_metadata_is_an_error() {
    for at in [600, 21] {
        let fs = new_store(1);
        let mut engine = open(&fs);
        put(&mut engine, &key("ds/.cnt/x"), &[7; 1000]);
        damage_first_record(&fs, at);
        let found = engine.reader().get(&key("ds/.cnt/x"));
        assert!(matches!(found, Err(StoreError::Damaged)));
    }
}

#[test]
fn i7_damage_is_still_visible_after_a_restart() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &[7; 1000]);
    put_new(&mut engine, &chunk(2), b"later batch");
    damage_first_record(&fs, 600);
    let engine = open(&fs.crash(1));
    assert_ne!(get(&engine, &chunk(1)).unwrap(), [7; 1000]);
}

#[test]
fn queued_uploads_share_next_sync() {
    let fs = new_store(1);
    let store = Store::open(fs.clone(), options()).unwrap();
    let (tx, rx) = mpsc::channel();
    let submit = |n: u8| {
        let tx = tx.clone();
        let reply = Box::new(move |result: Result<_, _>| tx.send(result.is_ok()).unwrap());
        store
            .submit(Op::Put {
                key: chunk(n),
                body: "x".into(),
                mode: PutMode::IfAbsent,
                reply,
            })
            .unwrap();
    };
    submit(0);
    assert!(rx.recv().unwrap());
    let before = fs.count(OpKind::Sync);
    let hold = fs.hold_syncs();
    submit(1);
    hold.wait_for_sync();
    for n in 2..30 {
        submit(n);
    }
    drop(hold);
    for _ in 1..30 {
        assert!(rx.recv().unwrap());
    }
    assert_eq!(fs.count(OpKind::Sync), before + 2);
    store.shutdown();
    let engine = open(&fs.crash(1));
    assert_eq!(engine.reader().list("b", "", "", 1000).entries.len(), 30);
}

#[test]
fn shutdown_seals_and_later_operations_are_refused() {
    let fs = new_store(1);
    let store = Store::open(fs.clone(), options()).unwrap();
    store.shutdown();
    let op = Op::Delete {
        keys: vec![],
        reply: Box::new(|_| ()),
    };
    assert!(matches!(store.submit(op), Err(StoreError::ShuttingDown)));
    assert!(common::try_open(&fs).is_ok(), "the lock is released");
}

#[test]
fn head_reports_the_same_as_get_without_reading() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"hello");
    let object = engine.reader().get(&key("a")).unwrap().unwrap();
    assert_eq!(object.info.size, 5);
    let before = fs.total_ops();
    assert_eq!(engine.reader().head(&key("a")), Some(object.info));
    assert_eq!(engine.reader().head(&key("b")), None);
    assert_eq!(fs.total_ops(), before);
    assert_eq!(engine.reader().object_count(), 1);
}

#[test]
fn idle_files_are_closed_and_reopened_on_demand() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"hello");
    let reader = engine.reader();
    assert_eq!(get(&engine, &key("a")).unwrap(), b"hello");
    assert_eq!(reader.close_idle_files(Duration::from_secs(60)), 1);
    assert_eq!(reader.close_idle_files(Duration::ZERO), 0);
    let before = fs.count(OpKind::Open);
    assert_eq!(get(&engine, &key("a")).unwrap(), b"hello");
    assert_eq!(get(&engine, &key("a")).unwrap(), b"hello");
    assert_eq!(fs.count(OpKind::Open), before + 1);
}

#[test]
fn many_segments_stay_readable_with_few_open_files() {
    let fs = new_store(1);
    let small = Options {
        segment_records: 1,
        load_threads: 8,
        ..options()
    };
    let mut engine = Engine::open(fs.clone(), small.clone()).unwrap();
    for i in 0..100 {
        put_new(&mut engine, &chunk(i), &[i]);
    }
    engine.close();
    // Started with several loader threads.
    let engine = Engine::open(fs, small).unwrap();
    for i in 0..100 {
        assert_eq!(get(&engine, &chunk(i)).unwrap(), [i]);
    }
    assert_eq!(
        engine.reader().close_idle_files(Duration::from_secs(60)),
        64
    );
}

#[test]
fn a_full_queue_is_reported_and_not_waited_for() {
    let fs = new_store(1);
    let store = Store::open(fs.clone(), options()).unwrap();
    let hold = fs.hold_syncs();
    let put = || Op::Put {
        key: key("a"),
        body: "x".into(),
        mode: PutMode::Replace,
        reply: Box::new(|_| ()),
    };
    store.submit(put()).unwrap();
    hold.wait_for_sync();
    for _ in 0..store::QUEUE_LEN {
        store.submit(put()).unwrap();
    }
    assert!(matches!(store.submit(put()), Err(StoreError::Busy)));
    drop(hold);
    store.shutdown();
}

#[test]
fn a_disk_error_while_reading_is_reported() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"x");
    fs.fail_nth(OpKind::Read, 1, EIO);
    assert!(matches!(
        engine.reader().get(&chunk(1)),
        Err(StoreError::Io(_))
    ));
    assert_eq!(get(&engine, &chunk(1)).unwrap(), b"x");
}
