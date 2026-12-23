//! Copying live records out of segments that are mostly dead or small.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

mod common;

use common::{
    Done, EIO, chunk, delete, get, key, new_store, open, options, put, put_new, try_open,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use store::{Engine, ObjectKey, Op, Options, PutMode, Reader, RealFs, Store, Vfs, create_store};
use testkit::{OpKind, SimFs};

const SEEDS: u64 = 50;

fn compact_all(engine: &mut Engine<SimFs>) {
    let done = (0..1000).any(|_| engine.compact().is_none());
    assert!(done, "compaction does not end");
}

/// Segment 1 has chunk 1 (40,000 bytes, deleted), `a` and chunk 2. Segment 2 has chunk 3.
fn mostly_dead(fs: &SimFs) -> Engine<SimFs> {
    let mut engine = open(fs);
    put_new(&mut engine, &chunk(1), &vec![1; 40_000]);
    put(&mut engine, &key("a"), b"one");
    put_new(&mut engine, &chunk(2), &[2; 6000]);
    put_new(&mut engine, &chunk(3), &vec![3; 40_000]);
    assert_eq!(delete(&mut engine, &chunk(1)), Done::Deleted);
    assert_eq!(fs.names("segments").len(), 2);
    engine
}

fn assert_mostly_dead_content(engine: &Engine<SimFs>) {
    assert_eq!(get(engine, &chunk(1)), None);
    assert_eq!(get(engine, &chunk(2)).unwrap(), [2; 6000]);
    assert_eq!(get(engine, &chunk(3)).unwrap(), vec![3; 40_000]);
    assert_eq!(get(engine, &key("a")).unwrap(), b"one");
}

/// A store with one small segment for each chunk from 1 to `count`.
fn small_segments(fs: &SimFs, count: u8) -> Engine<SimFs> {
    for n in 1..=count {
        let mut engine = open(fs);
        put_new(&mut engine, &chunk(n), &[n; 100]);
        engine.close();
    }
    open(fs)
}

#[test]
fn a_mostly_dead_segment_is_replaced() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    let info = engine.reader().head(&key("a")).unwrap();
    compact_all(&mut engine);
    assert_eq!(fs.names("segments"), ["0000000002.seg", "0000000003.seg"]);
    assert_mostly_dead_content(&engine);
    let stats = engine.reader().stats();
    assert_eq!((stats.compactions, stats.segments), (1, 2));
    // Header, 6 KB of records, footer and trailer, beside a segment of 44 KiB.
    assert!(stats.segment_bytes < 80 << 10, "{stats:?}");
    assert_eq!(fs.rewritten_blocks(), 0, "a synced block was rewritten");
    for seed in 0..SEEDS {
        let engine = open(&fs.crash(seed));
        assert_mostly_dead_content(&engine);
        assert_eq!(engine.reader().head(&key("a")).unwrap(), info);
    }
}

#[test]
fn small_segments_are_merged() {
    let fs = new_store(1);
    let mut engine = small_segments(&fs, 5);
    assert_eq!(fs.names("segments").len(), 5);
    compact_all(&mut engine);
    assert_eq!(fs.names("segments"), ["0000000006.seg"]);
    for n in 1..=5 {
        assert_eq!(get(&engine, &chunk(n)).unwrap(), [n; 100]);
    }
}

#[test]
fn an_output_does_not_exceed_the_limits() {
    let fs = new_store(1);
    drop(small_segments(&fs, 5));
    let few = Options {
        segment_records: 3,
        ..options()
    };
    let mut engine = Engine::open(fs.clone(), few).unwrap();
    compact_all(&mut engine);
    assert_eq!(fs.names("segments").len(), 2);

    // Four segments of 50 KB, each with 20 KB alive: two fit into one of 64 KiB, or three.
    let fs = new_store(1);
    let mut engine = open(&fs);
    for n in 1..=4 {
        put_new(&mut engine, &chunk(n), &vec![n; 20_000]);
        put_new(&mut engine, &chunk(n + 100), &vec![n; 30_000]);
    }
    engine.close();
    let mut engine = open(&fs);
    for n in 101..=104 {
        delete(&mut engine, &chunk(n));
    }
    compact_all(&mut engine);
    let largest = fs.names("segments").into_iter().map(|name| {
        let file = fs.open_read(format!("segments/{name}").as_ref()).unwrap();
        store::VfsFile::len(&file).unwrap()
    });
    assert!(largest.max().unwrap() <= (64 + 12) << 10);
    for n in 1..=4 {
        assert_eq!(get(&engine, &chunk(n)).unwrap(), vec![n; 20_000]);
    }
}

#[test]
fn nothing_happens_without_a_reason() {
    // One small segment alone.
    let fs = new_store(1);
    let mut engine = small_segments(&fs, 1);
    let before = fs.total_ops();
    assert_eq!(engine.compact(), None);
    assert!(!engine.wants_compaction());
    assert_eq!(fs.total_ops(), before);
    // Less than half dead.
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &vec![1; 20_000]);
    put_new(&mut engine, &chunk(2), &vec![2; 30_000]);
    put_new(&mut engine, &chunk(3), &vec![3; 30_000]);
    delete(&mut engine, &chunk(1));
    let before = fs.total_ops();
    assert!(engine.wants_compaction());
    assert_eq!(engine.compact(), None);
    assert_eq!(fs.total_ops(), before);
    // The segment in use, although it is mostly dead.
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &vec![1; 20_000]);
    put_new(&mut engine, &chunk(2), &[2; 100]);
    delete(&mut engine, &chunk(1));
    assert_eq!(engine.compact(), None);
}

#[test]
fn compaction_needs_free_space() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    fs.set_free_bytes((128 << 10) - 1);
    let before = fs.changes();
    assert_eq!(engine.compact(), None);
    assert_eq!(fs.changes(), before);
    // It is tried again after the next change, not all the time.
    assert!(!engine.wants_compaction());
    fs.set_free_bytes(128 << 10);
    delete(&mut engine, &key("b"));
    assert!(engine.wants_compaction());
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 1);
}

#[test]
fn a_store_low_on_space_can_make_room_again() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    fs.set_free_bytes((192 << 10) - 1);
    // More than the number of failures that make a store read-only.
    for _ in 0..5 {
        assert_eq!(put(&mut engine, &key("new"), b"x"), Done::Failed);
    }
    assert_eq!(get(&engine, &key("new")), None);
    assert!(!engine.reader().is_read_only());
    assert_eq!(delete(&mut engine, &key("new")), Done::Deleted);
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 1);

    fs.set_free_bytes(192 << 10);
    assert_eq!(put(&mut engine, &key("new"), b"x"), Done::Stored);
    // What exists already needs no space.
    fs.set_free_bytes(0);
    assert_eq!(put_new(&mut engine, &key("new"), b"x"), Done::Exists);
    assert_eq!(delete(&mut engine, &key("new")), Done::Deleted);
    assert_eq!(get(&engine, &key("new")), None);
}

#[test]
fn changes_during_compaction_win() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("replaced"), b"old");
    put(&mut engine, &key("deleted"), b"old");
    put(&mut engine, &key("kept"), b"old");
    put_new(&mut engine, &chunk(1), &vec![1; 40_000]);
    put_new(&mut engine, &chunk(2), &vec![2; 40_000]);
    delete(&mut engine, &chunk(1));
    // Choosing, then the first two records. The third changes before it is copied.
    for _ in 0..3 {
        engine.compact().unwrap();
    }
    put(&mut engine, &key("replaced"), b"new");
    delete(&mut engine, &key("deleted"));
    put(&mut engine, &key("kept"), b"new");
    compact_all(&mut engine);
    let check = |engine: &Engine<SimFs>| {
        assert_eq!(get(engine, &key("replaced")).unwrap(), b"new");
        assert_eq!(get(engine, &key("deleted")), None);
        assert_eq!(get(engine, &key("kept")).unwrap(), b"new");
    };
    check(&engine);
    for seed in 0..SEEDS {
        check(&open(&fs.crash(seed)));
    }
}

#[test]
fn a_source_that_dies_during_compaction_is_still_replaced() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    for _ in 0..2 {
        engine.compact().unwrap();
    }
    delete(&mut engine, &chunk(2));
    delete(&mut engine, &key("a"));
    assert!(fs.names("segments").contains(&"0000000001.seg".into()));
    compact_all(&mut engine);
    assert_eq!(fs.names("segments"), ["0000000002.seg"]);
    let engine = open(&fs.crash(1));
    assert_eq!(engine.reader().object_count(), 1);
}

/// Even if the log entry that says so is damaged later.
#[test]
fn a_newer_version_wins_without_the_delete_log() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 1);
    put(&mut engine, &key("a"), b"two");
    engine.close();
    let log = format!("deletes/{}", fs.names("deletes")[0]);
    let len = store::VfsFile::len(&fs.open_read(log.as_ref()).unwrap()).unwrap();
    fs.damage(&log, usize::try_from(len).unwrap() - 4096 + 40);
    assert_eq!(get(&open(&fs), &key("a")).unwrap(), b"two");
}

#[test]
fn a_mostly_dead_segment_is_not_kept_by_a_full_one() {
    let options = Options {
        segment_records: 4,
        ..options()
    };
    let fs = new_store(1);
    let mut engine = Engine::open(fs.clone(), options).unwrap();
    // Four tiny records, then two larger ones, then a segment in use.
    for n in 1..=4 {
        put_new(&mut engine, &chunk(n), &[n; 10]);
    }
    for n in 5..=8 {
        put_new(&mut engine, &chunk(n), &[n; 9000]);
    }
    put_new(&mut engine, &chunk(9), b"");
    for n in 5..=7 {
        delete(&mut engine, &chunk(n));
    }
    compact_all(&mut engine);
    // The segment that was in use is merged in a second run.
    assert_eq!(engine.reader().stats().compactions, 2);
    assert_eq!(get(&engine, &chunk(8)).unwrap(), [8; 9000]);
}

#[test]
fn damage_is_copied_as_it_is() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    // The header is one block, chunk 1 takes ten, `a` one.
    fs.damage("segments/0000000001.seg", 12 * 4096 + 3000);
    let damaged = get(&engine, &chunk(2)).unwrap();
    assert_ne!(damaged, [2; 6000]);
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 1);
    for engine in [engine, open(&fs.crash(1))] {
        let before = engine.reader().damaged_reads();
        assert_eq!(get(&engine, &chunk(2)).unwrap(), damaged);
        assert_eq!(engine.reader().damaged_reads(), before + 1);
    }
}

#[test]
fn an_unreadable_segment_is_left_alone() {
    let fs = new_store(1);
    drop(small_segments(&fs, 4));
    let mut engine = open(&fs);
    fs.break_sector("segments/0000000002.seg", 1);
    compact_all(&mut engine);
    assert!(!engine.reader().is_read_only());
    // The first output was given up, the second has everything else.
    assert_eq!(fs.names("segments"), ["0000000002.seg", "0000000006.seg"]);
    for n in [1, 3, 4] {
        assert_eq!(get(&engine, &chunk(n)).unwrap(), [n; 100]);
    }
    assert!(engine.reader().get(&chunk(2)).is_err());
}

#[test]
fn a_segment_without_footer_is_left_alone() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    // Its trailer is in the last block.
    let file = fs.open_read("segments/0000000001.seg".as_ref()).unwrap();
    let len = usize::try_from(store::VfsFile::len(&file).unwrap()).unwrap();
    fs.damage("segments/0000000001.seg", len - 4096);
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 0);
    assert_mostly_dead_content(&engine);
}

#[test]
fn abandoned_output_is_retired_before_sources_reused() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    for _ in 0..3 {
        engine.compact().unwrap();
    }
    // Everything is copied and synced, but the footer fails. The file cannot be removed.
    fs.fail_nth(OpKind::Sync, 1, EIO);
    fs.fail_nth(OpKind::Unlink, 1, EIO);
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 0);
    assert_mostly_dead_content(&engine);
    // It has an old version of this object.
    assert_eq!(put(&mut engine, &key("a"), b"two"), Done::Stored);
    compact_all(&mut engine);
    // The segment that was in use is merged in a second run.
    assert_eq!(engine.reader().stats().compactions, 2);
    assert!(fs.names("segments").contains(&"0000000003.seg".into()));
    for seed in 0..SEEDS {
        let engine = open(&fs.crash(seed));
        assert_eq!(get(&engine, &key("a")).unwrap(), b"two");
        assert_eq!(get(&engine, &chunk(2)).unwrap(), [2; 6000]);
    }
}

#[test]
fn a_failed_write_is_not_repeated_until_something_changes() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    fs.fail_nth(OpKind::Create, 1, EIO);
    assert_eq!(engine.compact(), None);
    assert!(!engine.wants_compaction());
    assert!(!engine.reader().is_read_only());
    put(&mut engine, &key("b"), b"");
    engine.compact().unwrap();
    fs.fail_nth(OpKind::Write, 1, EIO);
    assert_eq!(engine.compact(), None);
    assert!(!engine.wants_compaction());
    put(&mut engine, &key("b"), b"");
    compact_all(&mut engine);
    // The segment that was in use is merged in a second run.
    assert_eq!(engine.reader().stats().compactions, 2);
    assert_mostly_dead_content(&open(&fs.crash(1)));
}

#[test]
fn counted_output_with_damaged_footer_is_scanned() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    compact_all(&mut engine);
    engine.close();
    let path = "segments/0000000003.seg";
    let file = fs.open_read(path.as_ref()).unwrap();
    let len = usize::try_from(store::VfsFile::len(&file).unwrap()).unwrap();
    for block in [1, 2] {
        // First only the trailer, then the footer too.
        fs.damage(path, len - block * 4096);
        assert_mostly_dead_content(&open(&fs.crash(1)));
    }
}

#[test]
fn an_unfinished_output_is_discarded_at_the_next_start() {
    let fs = new_store(1);
    let mut engine = mostly_dead(&fs);
    for _ in 0..3 {
        engine.compact().unwrap();
    }
    assert_eq!(fs.names("segments").len(), 3);
    drop(engine);
    let mut engine = open(&fs);
    let output = "0000000003.seg".to_owned();
    assert!(!fs.names("segments").contains(&output));
    assert_mostly_dead_content(&engine);
    compact_all(&mut engine);
    assert_eq!(engine.reader().stats().compactions, 1);
    // Its number is not used again.
    assert!(!fs.names("segments").contains(&output));
    assert_mostly_dead_content(&engine);
}

#[test]
fn a_read_only_store_is_not_compacted() {
    let fs = new_store(1);
    drop(mostly_dead(&fs));
    fs.fail_always(OpKind::Write, EIO);
    let mut engine = try_open(&fs).unwrap();
    assert!(engine.reader().is_read_only());
    assert!(!engine.wants_compaction());
    assert_eq!(engine.compact(), None);
}

fn wait_for_compactions<V: Vfs>(reader: &Reader<V>, count: u64) {
    let start = Instant::now();
    while reader.stats().compactions < count {
        assert!(start.elapsed() < Duration::from_secs(20), "not compacted");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn submit<V: Vfs>(store: &Store<V>, key: ObjectKey, body: Vec<u8>) {
    let (tx, rx) = mpsc::channel();
    let op = Op::Put {
        key,
        body: body.into(),
        mode: PutMode::Replace,
        reply: Box::new(move |result| tx.send(result).unwrap()),
    };
    store.submit(op).unwrap();
    rx.recv().unwrap().unwrap();
}

#[test]
fn compaction_waits_until_uploads_pause() {
    let fs = new_store(1);
    drop(mostly_dead(&fs));
    let options = Options {
        compaction_idle: Duration::from_secs(1),
        ..options()
    };
    let store = Store::open(fs, options).unwrap();
    for _ in 0..30 {
        submit(&store, key("b"), vec![]);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(store.reader().stats().compactions, 0);
    wait_for_compactions(store.reader(), 1);
    store.shutdown();
}

#[test]
fn compaction_is_slowed_down_and_can_be_switched_off() {
    let fs = new_store(1);
    drop(mostly_dead(&fs));
    let options = |compaction| Options {
        compaction,
        compaction_idle: Duration::ZERO,
        compaction_rate: 12_000,
        ..options()
    };
    let store = Store::open(fs.clone(), options(false)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(store.reader().stats().compactions, 0);
    store.shutdown();
    drop(store);
    let start = Instant::now();
    let store = Store::open(fs, options(true)).unwrap();
    wait_for_compactions(store.reader(), 1);
    // 6 KB at 12 KB per second.
    assert!(start.elapsed() > Duration::from_millis(450));
    store.shutdown();
}

#[test]
fn reads_never_fail_during_compaction() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["segments", "deletes"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    let fs = RealFs::new(dir.path());
    create_store(&fs, [1; 16], 1).unwrap();
    let options = Options {
        compaction_idle: Duration::ZERO,
        ..options()
    };
    let store = Store::open(fs, options).unwrap();
    for n in 0..100 {
        submit(&store, chunk(n), vec![n; 5000]);
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    for n in (0..100).step_by(4) {
                        let object = store.reader().get(&chunk(n)).unwrap().unwrap();
                        assert_eq!(object.body, vec![n; 5000]);
                    }
                }
            });
        }
        for n in (0..100).filter(|n| n % 4 != 0) {
            let (tx, rx) = mpsc::channel();
            let op = Op::Delete {
                keys: vec![chunk(n)],
                reply: Box::new(move |result| tx.send(result).unwrap()),
            };
            store.submit(op).unwrap();
            rx.recv().unwrap().unwrap();
        }
        wait_for_compactions(store.reader(), 2);
        std::thread::sleep(Duration::from_millis(200));
        stop.store(true, Ordering::Relaxed);
    });
    store.shutdown();
}
