//! Starting on what an earlier run left behind.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

mod common;

use common::{
    Do, Done, ENOSPC, batch, chunk, delete, get, key, new_store, open, options, put, put_new,
    try_open,
};
use std::path::Path;
use store::{Engine, OpenError, Options, Vfs, VfsFile};
use testkit::{OpKind, SimFs};

#[test]
fn final_batch_is_rewritten_before_serving() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"old");
    // The next batch is written but the process dies before its sync.
    fs.stop_after(1);
    assert_eq!(put(&mut engine, &key("a"), b"new"), Done::Failed);
    let after_kill = fs.process_crash();
    let engine = open(&after_kill);
    let served = get(&engine, &key("a")).unwrap();
    assert_eq!(served, b"new");
    for seed in 0..100 {
        assert_eq!(
            get(&open(&after_kill.crash(seed)), &key("a")).unwrap(),
            served
        );
    }
}

#[test]
fn older_version_survives_a_crash_while_the_final_batch_is_rewritten() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"old");
    engine.close();
    let mut engine = open(&fs.clone());
    put(&mut engine, &key("x"), b"");
    fs.stop_after(1);
    put(&mut engine, &key("a"), b"new");
    for stop in 0..30 {
        let fs = fs.process_crash();
        fs.stop_after(stop);
        let _ = try_open(&fs);
        for seed in 0..30 {
            let found = get(&open(&fs.crash(seed)), &key("a"));
            assert!(found.is_some(), "stop {stop}, seed {seed}");
        }
    }
}

#[test]
fn i5_ids_are_never_reused() {
    let mut fs = new_store(1);
    let mut highest = String::new();
    for seed in 0..10 {
        let mut engine = open(&fs);
        put(&mut engine, &key("a"), b"x");
        let newest = fs.names("segments").pop().unwrap();
        assert!(newest > highest, "{newest} after {highest}");
        highest = newest;
        delete(&mut engine, &key("a"));
        fs = fs.crash(seed);
    }
}

#[test]
fn i8_refuses_without_identity() {
    let fs = SimFs::new(&["", "segments", "deletes"], 1);
    assert!(matches!(try_open(&fs), Err(OpenError::NotAStore)));
    let fs = new_store(1);
    fs.damage("STORE", 20);
    assert!(matches!(try_open(&fs), Err(OpenError::DamagedIdentity)));
}

#[test]
fn i8_refuses_while_another_instance_runs() {
    let fs = new_store(1);
    let engine = open(&fs);
    assert!(matches!(try_open(&fs), Err(OpenError::Locked)));
    drop(engine);
    assert!(try_open(&fs).is_ok());
}

/// A store with three closed segments, each with one live chunk.
fn three_segments() -> SimFs {
    let fs = new_store(1);
    for i in 1..=3 {
        let mut engine = open(&fs);
        put_new(&mut engine, &chunk(i), b"x");
        engine.close();
    }
    assert_eq!(fs.names("segments").len(), 3);
    fs
}

#[test]
fn i8_refuses_when_a_segment_is_missing() {
    // Also for the newest one, which only the delete log knows about.
    for missing in 0..3 {
        let fs = three_segments();
        let name = fs.names("segments")[missing].clone();
        let id: u64 = name[..10].parse().unwrap();
        fs.unlink(Path::new(&format!("segments/{name}"))).unwrap();
        assert!(matches!(try_open(&fs), Err(OpenError::MissingSegments(ids)) if ids == [id]));
        let accept = Options {
            accept_missing: true,
            ..options()
        };
        drop(Engine::open(fs.clone(), accept).unwrap());
        let engine = open(&fs);
        assert_eq!(engine.reader().list("b", "", "", 10).entries.len(), 2);
    }
}

#[test]
fn i8_refuses_a_segment_it_cannot_classify() {
    let fs = three_segments();
    let path = format!("segments/{}", fs.names("segments")[0]);
    fs.damage(&path, 30);
    assert!(matches!(try_open(&fs), Err(OpenError::DamagedSegment(_))));
    assert_eq!(fs.names("segments").len(), 3, "the file is left alone");
}

#[test]
fn segment_without_header_or_records_is_removed() {
    let fs = new_store(1);
    drop(open(&fs));
    fs.create_new(Path::new("segments/0000000001.seg")).unwrap();
    let mut engine = open(&fs);
    assert_eq!(fs.names("segments"), [""; 0]);
    put(&mut engine, &key("a"), b"x");
    assert_eq!(fs.names("segments"), ["0000000002.seg"]);
}

#[test]
fn damaged_footer_falls_back_to_scanning() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for i in 0..5 {
        put_new(&mut engine, &chunk(i), &[i; 100]);
    }
    engine.close();
    let path = format!("segments/{}", fs.names("segments")[0]);
    let len = fs.open_read(Path::new(&path)).unwrap().len().unwrap();
    fs.damage(&path, usize::try_from(len).unwrap() - 4096 + 20);
    let engine = open(&fs);
    for i in 0..5 {
        assert_eq!(get(&engine, &chunk(i)).unwrap(), [i; 100]);
    }
}

#[test]
fn full_array_starts_read_only() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"1");
    put(&mut engine, &key("a"), b"2");
    put_new(&mut engine, &chunk(1), b"x");
    let full = fs.crash(1);
    full.fail_always(OpKind::Write, ENOSPC);
    let mut engine = open(&full);
    assert!(engine.reader().is_read_only());
    assert_eq!(get(&engine, &key("a")).unwrap(), b"2");
    assert_eq!(get(&engine, &chunk(1)).unwrap(), b"x");
    assert_eq!(put(&mut engine, &key("a"), b"3"), Done::Failed);
    // Space was freed.
    let engine = open(&full.crash(1));
    assert!(!engine.reader().is_read_only());
    assert_eq!(get(&engine, &key("a")).unwrap(), b"2");
}

#[test]
fn stray_files_are_ignored_and_kept() {
    let fs = new_store(1);
    let stray = [
        "segments/.fuse_hidden0001",
        "segments/1.seg",
        "deletes/notes.txt",
        "deletes/00000000001.log",
    ];
    for path in stray {
        fs.create_new(Path::new(path))
            .unwrap()
            .write_all_vectored_at(&[b"hi"], 0)
            .unwrap();
    }
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"x");
    engine.close();
    let engine = open(&fs);
    assert_eq!(get(&engine, &key("a")).unwrap(), b"x");
    for path in stray {
        assert!(fs.open_read(Path::new(path)).is_ok(), "{path}");
    }
}

#[test]
fn log_generations_are_rotated_and_keep_their_meaning() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(9), b"stays");
    // Every delete takes a 4 KiB block, and a generation may have 64 KiB.
    for i in 0..60 {
        put(&mut engine, &key("a"), &[i]);
    }
    assert_eq!(fs.names("deletes").len(), 1);
    assert_ne!(fs.names("deletes"), ["0000000001.log"]);
    let engine = open(&fs.crash(1));
    assert_eq!(get(&engine, &key("a")).unwrap(), [59]);
    assert_eq!(get(&engine, &chunk(9)).unwrap(), b"stays");
    assert_eq!(fs.crash(2).names("deletes").len(), 1);
}

#[test]
fn dead_segments_are_unlinked() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for i in 0..12 {
        put_new(&mut engine, &chunk(i), &vec![i; 20_000]);
    }
    let before = fs.names("segments").len();
    batch(&mut engine, vec![Do::Delete((0..11).map(chunk).collect())]);
    let after = fs.names("segments").len();
    assert!(before == 4 && after == 1, "{before} then {after}");
    let engine = open(&fs.crash(1));
    assert_eq!(get(&engine, &chunk(11)).unwrap(), vec![11; 20_000]);
    assert_eq!(engine.reader().list("b", "", "", 100).entries.len(), 1);
}

#[test]
fn restarting_without_changes_does_not_grow_the_store() {
    let fs = three_segments();
    for _ in 0..3 {
        drop(open(&fs));
    }
    assert_eq!(fs.names("segments").len(), 3);
    assert_eq!(fs.names("deletes").len(), 1);
}

#[test]
fn scanned_segments_get_a_footer() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for i in 0..5 {
        put_new(&mut engine, &chunk(i), &[i; 9000]);
    }
    let fs = fs.process_crash();
    let first = "segments/0000000001.seg";
    let len = |fs: &SimFs| fs.open_read(Path::new(first)).unwrap().len().unwrap();
    let before = len(&fs);
    // Not while the store cannot be written.
    let full = fs.process_crash();
    full.fail_always(OpKind::Create, ENOSPC);
    drop(open(&full));
    assert_eq!(len(&full), before);
    drop(open(&fs));
    assert_eq!(len(&fs), before + 8192);
    // The next start finds everything without scanning, and changes nothing.
    let engine = open(&fs);
    assert_eq!(len(&fs), before + 8192);
    assert_eq!(engine.reader().object_count(), 5);
}

#[test]
fn segments_from_earlier_runs_are_removed_once_they_are_dead() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"x");
    engine.close();
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(2), b"y");
    assert_eq!(fs.names("segments").len(), 2);
    delete(&mut engine, &chunk(1));
    assert_eq!(fs.names("segments"), ["0000000002.seg"]);
}

#[test]
fn the_log_is_rotated_even_if_it_never_has_exactly_the_limit() {
    let fs = new_store(1);
    let limit = Options {
        log_bytes: 10_000,
        ..options()
    };
    let mut engine = Engine::open(fs.clone(), limit).unwrap();
    for i in 0..20 {
        put(&mut engine, &key("a"), &[i]);
    }
    let log = format!("deletes/{}", fs.names("deletes")[0]);
    let len = fs.open_read(Path::new(&log)).unwrap().len().unwrap();
    assert!(len <= 4 * 4096, "{len}");
}

#[test]
fn modification_time_is_now_and_survives_a_rewrite() {
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let fs = new_store(1);
    let mut engine = open(&fs);
    let before = now();
    put(&mut engine, &key("a"), b"x");
    let mtime = engine.reader().head(&key("a")).unwrap().mtime;
    assert!((before..=now()).contains(&u64::from(mtime)));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let engine = open(&fs.process_crash());
    assert_eq!(engine.reader().head(&key("a")).unwrap().mtime, mtime);
}

/// Every start writes a new log, which has to repeat what the old one said.
#[test]
fn deletes_survive_several_restarts() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"x");
    put_new(&mut engine, &chunk(2), b"y");
    delete(&mut engine, &chunk(1));
    engine.close();
    for _ in 0..3 {
        let engine = open(&fs);
        assert_eq!(get(&engine, &chunk(1)), None);
        assert_eq!(get(&engine, &chunk(2)).unwrap(), b"y");
        engine.close();
    }
}

#[test]
fn stats_describe_the_segments() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &[1; 1000]);
    put_new(&mut engine, &chunk(2), &[2; 1000]);
    let one = engine.reader().stats();
    assert_eq!((one.batches, one.operations, one.segments), (2, 2, 1));
    // The header and one block for each batch.
    assert_eq!(one.segment_bytes, 3 * 4096);
    assert!((2000..2400).contains(&one.live_bytes), "{one:?}");
    delete(&mut engine, &chunk(1));
    let two = engine.reader().stats();
    assert_eq!(two.live_bytes * 2, one.live_bytes);
    assert_eq!(two.segment_bytes, one.segment_bytes);
    // The same after a start, except for the new footer: two more blocks.
    let again = open(&fs.crash(1)).reader().stats();
    assert_eq!((again.batches, again.live_bytes), (0, two.live_bytes));
    engine.close();
    let again = open(&fs).reader().stats();
    assert_eq!(again.segment_bytes, one.segment_bytes + 2 * 4096);
    assert_eq!(again.live_bytes, two.live_bytes);
}
