//! Checking a store without changing it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

mod common;

use common::{EIO, chunk, delete, key, new_store, open, put, put_new};
use store::{OpenError, Vfs, VfsFile, fsck};
use testkit::{OpKind, SimFs};

const FIRST: &str = "segments/0000000001.seg";

/// Chunk 1 is dead. Then come chunk 2, `a` and chunk 3, each in a batch of its own.
fn store() -> SimFs {
    let fs = new_store(1);
    let mut engine = open(&fs);
    put_new(&mut engine, &chunk(1), &[1; 6000]);
    put_new(&mut engine, &chunk(2), &[2; 6000]);
    put(&mut engine, &key("a"), b"one");
    put_new(&mut engine, &chunk(3), &[3; 6000]);
    delete(&mut engine, &chunk(1));
    engine.close();
    fs
}

/// Checks a store, makes sure that nothing changed, and returns objects and problems.
fn check(fs: &SimFs) -> (usize, Vec<String>) {
    let before = fs.changes();
    let mut problems = Vec::new();
    let objects = fsck(fs.clone(), &mut |problem| problems.push(problem)).unwrap();
    assert_eq!(fs.changes(), before);
    (objects, problems)
}

fn check_one_problem(fs: &SimFs, objects: usize, what: &str) {
    let (found, problems) = check(fs);
    assert_eq!((found, problems.len()), (objects, 1), "{problems:?}");
    assert!(problems[0].contains(what), "{problems:?}");
}

#[test]
fn a_good_store_has_no_problems() {
    assert_eq!(check(&new_store(1)), (0, vec![]));
    let fs = store();
    assert_eq!(check(&fs), (3, vec![]));
    // After a crash, before anything was repaired.
    let mut engine = open(&fs);
    put(&mut engine, &key("a"), b"two");
    put(&mut engine, &key("b"), b"two");
    for seed in 0..20 {
        assert_eq!(check(&fs.crash(seed)), (4, vec![]));
    }
    // During a compaction and after it.
    for n in 4..8 {
        put_new(&mut engine, &chunk(n), &vec![n; 20_000]);
    }
    for n in 2..7 {
        delete(&mut engine, &chunk(n));
    }
    for _ in 0..2 {
        engine.compact().unwrap();
    }
    assert_eq!(check(&fs.crash(1)), (3, vec![]));
    while engine.compact().is_some() {}
    assert_eq!(engine.reader().stats().compactions, 1);
    assert_eq!(check(&fs.crash(1)), (3, vec![]));
}

#[test]
fn damaged_records_are_reported() {
    let fs = store();
    // Blocks: header, chunk 1 (two), chunk 2 (two), `a`, chunk 3 (two).
    fs.damage(FIRST, 4096 + 3000);
    assert_eq!(check(&fs), (3, vec![]), "a dead record does not matter");
    fs.damage(FIRST, 3 * 4096 + 3000);
    check_one_problem(&fs, 3, chunk(2).key());
    fs.damage(FIRST, 5 * 4096);
    let (_, problems) = check(&fs);
    assert_eq!(problems.len(), 2);
    assert!(problems[1].contains("b/a"), "{problems:?}");
}

#[test]
fn unreadable_records_are_reported() {
    let fs = store();
    fs.break_sector(FIRST, 4);
    check_one_problem(&fs, 3, chunk(2).key());
}

#[test]
fn a_damaged_footer_is_reported() {
    let fs = store();
    let len = fs.open_read(FIRST.as_ref()).unwrap().len().unwrap();
    fs.damage(FIRST, usize::try_from(len).unwrap() - 4096 * 2);
    check_one_problem(&fs, 3, "segment 1");
}

#[test]
fn a_lost_part_of_a_segment_is_reported() {
    let fs = new_store(1);
    let mut engine = open(&fs);
    for n in 1..=3 {
        put_new(&mut engine, &chunk(n), &[n; 100]);
    }
    drop(engine);
    // The record in the middle is not in any footer, so nobody knows its name.
    fs.damage(FIRST, 2 * 4096);
    check_one_problem(&fs, 2, "segment 1");
}

#[test]
fn a_damaged_header_is_reported_and_the_rest_still_checked() {
    let fs = store();
    let mut engine = open(&fs);
    put(&mut engine, &key("b"), b"");
    engine.close();
    fs.damage(FIRST, 0);
    check_one_problem(&fs, 1, "segment 1");
}

#[test]
fn missing_files_are_reported() {
    let fs = store();
    fs.unlink(FIRST.as_ref()).unwrap();
    check_one_problem(&fs, 0, "missing");
    let fs = store();
    for name in fs.names("deletes") {
        fs.unlink(format!("deletes/{name}").as_ref()).unwrap();
    }
    // Chunk 1 is back, because nothing says that it was deleted.
    check_one_problem(&fs, 4, "delete log");
}

#[test]
fn a_store_in_use_is_refused() {
    let fs = store();
    let engine = open(&fs);
    let result = fsck(fs.clone(), &mut |_| ());
    assert!(matches!(result, Err(OpenError::Locked)));
    drop(engine);
    fs.fail_nth(OpKind::Open, 1, EIO);
    assert!(fsck(fs, &mut |_| ()).is_err());
}
