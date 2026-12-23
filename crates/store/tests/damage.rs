//! Starting on damaged, unreadable or missing files.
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
use std::path::Path;
use store::{Engine, Op, OpenError, Options, PutMode, RealFs, StoreError, Vfs, VfsFile};
use testkit::{OpKind, SimFs};

const FIRST: &str = "segments/0000000001.seg";

/// A segment without a footer that holds chunks 1 to 3. Each takes blocks 1-3, 4-6 and 7-9.
fn unsealed() -> SimFs {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for i in 1..=3 {
        put_new(&mut engine, &chunk(i), &[i; 9000]);
    }
    fs.process_crash()
}

#[test]
fn a_bad_sector_costs_only_the_object_on_it() {
    // In the payload: the object is known, reading it fails.
    let fs = unsealed();
    fs.break_sector(FIRST, 2);
    for _ in 0..2 {
        let engine = open(&fs);
        assert!(!engine.reader().is_read_only());
        assert!(matches!(
            engine.reader().get(&chunk(1)),
            Err(StoreError::Io(_))
        ));
        assert_eq!(get(&engine, &chunk(2)).unwrap(), [2; 9000]);
        assert_eq!(get(&engine, &chunk(3)).unwrap(), [3; 9000]);
    }
    // In the header: the object cannot be found, the others can.
    let fs = unsealed();
    fs.break_sector(FIRST, 4);
    let engine = open(&fs);
    assert_eq!(get(&engine, &chunk(1)).unwrap(), [1; 9000]);
    assert_eq!(get(&engine, &chunk(2)), None);
    assert_eq!(get(&engine, &chunk(3)).unwrap(), [3; 9000]);
}

/// A footer would make the loss permanent, although the sector may be readable again later.
#[test]
fn a_segment_with_a_bad_sector_gets_no_footer() {
    let fs = unsealed();
    let len = || fs.open_read(Path::new(FIRST)).unwrap().len().unwrap();
    let before = len();
    fs.break_sector(FIRST, 4);
    assert_eq!(open(&fs).reader().object_count(), 2);
    assert_eq!(len(), before);
}

#[test]
fn a_bad_sector_after_a_failed_write_does_not_stop_the_next_start() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &[1; 9000]);
    fs.fail_nth(OpKind::Sync, 1, EIO);
    assert_eq!(put_new(&mut engine, &chunk(2), &[2; 9000]), Done::Failed);
    assert_eq!(put_new(&mut engine, &chunk(2), &[2; 9000]), Done::Stored);
    engine.close();
    fs.break_sector(FIRST, 5);
    let engine = open(&fs);
    assert_eq!(get(&engine, &chunk(1)).unwrap(), [1; 9000]);
    assert_eq!(get(&engine, &chunk(2)).unwrap(), [2; 9000]);
}

#[test]
fn an_unreadable_footer_falls_back_to_scanning() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"x");
    engine.close();
    for block in [2, 3] {
        let fs = fs.crash(1);
        fs.break_sector(FIRST, block);
        assert_eq!(get(&open(&fs), &chunk(1)).unwrap(), b"x");
    }
}

/// The disk may only be unreachable for now, so nothing on it may be given up.
#[test]
fn unreadable_segments_are_never_removed() {
    let fs = unsealed();
    for block in 1..10 {
        fs.break_sector(FIRST, block);
    }
    let engine = open(&fs);
    assert_eq!(get(&engine, &chunk(1)), None);
    drop(engine);
    assert!(fs.names("segments").contains(&"0000000001.seg".to_owned()));

    let fs = unsealed();
    fs.break_sector(FIRST, 0);
    assert!(
        matches!(try_open(&fs), Err(OpenError::Io { .. })),
        "cannot be classified"
    );
    assert_eq!(fs.names("segments"), ["0000000001.seg"]);
}

#[test]
fn refuses_without_a_delete_log() {
    let fs = new_store(1);
    for i in 1..=3 {
        let mut engine = open(&fs);
        put_new(&mut engine, &chunk(i), b"x");
        engine.close();
    }
    for log in fs.names("deletes") {
        fs.unlink(Path::new(&format!("deletes/{log}"))).unwrap();
    }
    fs.unlink(Path::new("segments/0000000003.seg")).unwrap();
    assert!(matches!(try_open(&fs), Err(OpenError::MissingLog)));
    let accept = Options {
        accept_missing: true,
        ..options()
    };
    let engine = Engine::open(fs, accept).unwrap();
    assert_eq!(engine.reader().object_count(), 2);
}

#[test]
fn refuses_when_everything_but_the_identity_is_gone() {
    let fs = new_store(1);
    for log in fs.names("deletes") {
        fs.unlink(Path::new(&format!("deletes/{log}"))).unwrap();
    }
    assert!(matches!(try_open(&fs), Err(OpenError::MissingLog)));
}

#[test]
fn refuses_when_the_only_log_block_is_damaged() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"x");
    put_new(&mut engine, &chunk(2), b"y");
    delete(&mut engine, &chunk(1));
    engine.close();
    drop(open(&fs));
    fs.damage(&format!("deletes/{}", fs.names("deletes")[0]), 40);
    assert!(matches!(try_open(&fs), Err(OpenError::MissingLog)));
}

#[test]
fn refuses_when_a_finished_segment_became_empty() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), b"x");
    engine.close();
    fs.unlink(Path::new(FIRST)).unwrap();
    fs.create_new(Path::new(FIRST)).unwrap();
    assert!(matches!(try_open(&fs), Err(OpenError::DamagedSegment(1))));
    assert_eq!(fs.names("segments"), ["0000000001.seg"]);
}

#[test]
fn damage_in_a_sealed_segment_stays_visible_without_its_footer() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &[7; 1000]);
    engine.close();
    fs.damage(FIRST, 4096 + 600);
    fs.damage(FIRST, 8192 + 20);
    assert_ne!(get(&open(&fs), &chunk(1)).unwrap(), [7; 1000]);
}

#[test]
fn unusual_keys_survive_a_restart() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    let keys = [
        "ds/a b",
        "ds/a+b",
        "ds/a%20b",
        "ds/2026-12-22T10:00:00Z",
        "ds/ž",
    ]
    .map(key);
    for (key, body) in keys.iter().zip(1..) {
        put(&mut engine, key, &[body]);
    }
    let engine = open(&fs.crash(1));
    for (key, body) in keys.iter().zip(1..) {
        assert_eq!(get(&engine, key).unwrap(), [body]);
    }
}

#[test]
fn identity_problems_are_told_apart() {
    let fs = new_store(1);
    fs.break_sector("STORE", 0);
    assert!(matches!(try_open(&fs), Err(OpenError::Io { .. })));
    let fs = new_store(1);
    fs.fail_nth(OpKind::Open, 1, EIO);
    assert!(matches!(try_open(&fs), Err(OpenError::Io { .. })));
    let fs = SimFs::new(&["", "segments", "deletes"], 1);
    fs.create_new(Path::new("STORE")).unwrap();
    assert!(matches!(try_open(&fs), Err(OpenError::DamagedIdentity)));
}

#[test]
fn a_store_of_a_newer_version_is_not_called_damaged() {
    let with_version = |version: u32, intact: bool| {
        let mut block = vec![0; 4096];
        let old = new_store(1).open_read(Path::new("STORE")).unwrap();
        old.read_exact_at(&mut block, 0).unwrap();
        block[12..16].copy_from_slice(&version.to_le_bytes());
        let crc = crc32c::crc32c(&block[12..]) ^ u32::from(!intact);
        block[8..12].copy_from_slice(&crc.to_le_bytes());
        let fs = SimFs::new(&["", "segments", "deletes"], 1);
        let file = fs.create_new(Path::new("STORE")).unwrap();
        file.write_all_vectored_at(&[&block], 0).unwrap();
        fs
    };
    // There is no delete log either, but the version comes first.
    let newer = with_version(2, true);
    assert!(matches!(try_open(&newer), Err(OpenError::NewerVersion)));
    let checked = store::fsck(newer, &mut |_| {});
    assert!(matches!(checked, Err(OpenError::NewerVersion)));
    assert!(matches!(
        try_open(&with_version(1, true)),
        Err(OpenError::MissingLog)
    ));
    for damaged in [with_version(2, false), with_version(0, true)] {
        assert!(matches!(
            try_open(&damaged),
            Err(OpenError::DamagedIdentity)
        ));
    }
}

#[test]
fn refuses_a_segment_that_belongs_elsewhere() {
    let store = |uuid| {
        let dir = tempfile::tempdir().unwrap();
        for name in ["segments", "deletes"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let fs = RealFs::new(dir.path());
        store::create_store(&fs, uuid, 1).unwrap();
        let mut engine = Engine::open(fs, options()).unwrap();
        for n in 1..=2 {
            engine.apply_batch(vec![Op::Put {
                key: chunk(n),
                body: vec![n; 50_000].into(),
                mode: PutMode::Replace,
                reply: Box::new(|result| assert!(result.is_ok())),
            }]);
        }
        engine.close();
        dir
    };
    let path = |dir: &tempfile::TempDir, n| dir.path().join(format!("segments/000000000{n}.seg"));
    let reopen = |dir: &tempfile::TempDir| Engine::open(RealFs::new(dir.path()), options()).err();
    // The right store, the wrong number.
    let dir = store([1; 16]);
    std::fs::copy(path(&dir, 1), path(&dir, 2)).unwrap();
    assert!(matches!(reopen(&dir), Some(OpenError::DamagedSegment(2))));
    // The right number, the wrong store.
    let (dir, other) = (store([1; 16]), store([2; 16]));
    std::fs::copy(path(&other, 1), path(&dir, 1)).unwrap();
    assert!(matches!(reopen(&dir), Some(OpenError::DamagedSegment(1))));
}
