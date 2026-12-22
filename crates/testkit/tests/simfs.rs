//! The simulator itself: what survives a crash, and how faults behave.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "test code"
)]

use std::collections::HashSet;
use std::path::Path;
use store::{Vfs, VfsFile};
use testkit::{OpKind, SimFile, SimFs};

const EIO: i32 = 5;
const ENOSPC: i32 = 28;
const BLOCK: usize = 4096;
const SEEDS: u64 = 200;

fn fs() -> SimFs {
    SimFs::new(&["d"], 1)
}

fn p() -> &'static Path {
    Path::new("d/f")
}

/// A file whose name is durable but whose content is still empty.
fn durable_name(fs: &SimFs) -> SimFile {
    let f = fs.create_new(p()).unwrap();
    f.sync_all().unwrap();
    fs.sync_dir(Path::new("d")).unwrap();
    f
}

fn blocks(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| vec![u8::try_from(i + 1).unwrap(); BLOCK])
        .collect()
}

fn content(fs: &SimFs) -> Vec<u8> {
    let f = fs.open_read(p()).unwrap();
    let mut buf = vec![0; usize::try_from(f.len().unwrap()).unwrap()];
    f.read_exact_at(&mut buf, 0).unwrap();
    buf
}

/// Whether block `i` survived completely.
fn has_block(data: &[u8], i: usize) -> bool {
    data.len() >= (i + 1) * BLOCK && data[i * BLOCK..(i + 1) * BLOCK] == blocks(i + 1)[i * BLOCK..]
}

#[test]
fn synced_data_survives_every_seed() {
    let fs = fs();
    let f = durable_name(&fs);
    f.write_all_vectored_at(&[&blocks(4)], 0).unwrap();
    f.sync_all().unwrap();
    f.write_all_vectored_at(&[b"unsynced"], 4 * BLOCK as u64)
        .unwrap();
    for seed in 0..SEEDS {
        assert_eq!(content(&fs.crash(seed))[..4 * BLOCK], blocks(4));
    }
}

#[test]
fn unsynced_data_is_lost_for_some_seed() {
    let fs = fs();
    durable_name(&fs)
        .write_all_vectored_at(&[&blocks(1)], 0)
        .unwrap();
    let kept = (0..SEEDS)
        .filter(|s| has_block(&content(&fs.crash(*s)), 0))
        .count();
    assert!(kept > 0 && kept < SEEDS as usize, "kept {kept}");
}

#[test]
fn later_block_can_survive_without_earlier() {
    let fs = fs();
    durable_name(&fs)
        .write_all_vectored_at(&[&blocks(2)], 0)
        .unwrap();
    assert!((0..SEEDS).any(|s| {
        let c = content(&fs.crash(s));
        !has_block(&c, 0) && has_block(&c, 1)
    }));
}

#[test]
fn blocks_can_be_torn_at_sector_boundaries() {
    let fs = fs();
    durable_name(&fs)
        .write_all_vectored_at(&[&blocks(1)], 0)
        .unwrap();
    let mut torn = 0;
    for s in 0..SEEDS {
        let c = content(&fs.crash(s));
        for sector in c.chunks(512) {
            assert!(
                sector.iter().all(|b| *b == sector[0]),
                "torn inside a sector"
            );
        }
        torn += usize::from(c.contains(&1) && !has_block(&c, 0));
    }
    assert!(torn > 0);
}

#[test]
fn names_need_a_directory_sync() {
    let fs = fs();
    fs.create_new(p()).unwrap().sync_all().unwrap();
    let kept = |fs: &SimFs| {
        (0..SEEDS)
            .filter(|s| fs.crash(*s).open_read(p()).is_ok())
            .count()
    };
    let k = kept(&fs);
    assert!(k > 0 && k < SEEDS as usize);
    fs.sync_dir(Path::new("d")).unwrap();
    assert_eq!(kept(&fs), SEEDS as usize);
    fs.unlink(p()).unwrap();
    let k = kept(&fs);
    assert!(k > 0 && k < SEEDS as usize);
    fs.sync_dir(Path::new("d")).unwrap();
    assert_eq!(kept(&fs), 0);
}

#[test]
fn process_crash_keeps_unsynced_data_readable() {
    let fs = fs();
    let f = durable_name(&fs);
    assert!(f.try_lock().unwrap());
    f.write_all_vectored_at(&[&blocks(1)], 0).unwrap();
    let next = fs.process_crash();
    assert_eq!(content(&next), blocks(1));
    assert!(
        next.open_read(p()).unwrap().try_lock().unwrap(),
        "lock is released"
    );
    assert!(
        (0..SEEDS).any(|s| !has_block(&content(&next.crash(s)), 0)),
        "still not durable"
    );
}

#[test]
fn failed_sync_then_ok_sync_does_not_make_data_durable() {
    let mut lost = 0;
    let mut kept = 0;
    for seed in 0..SEEDS {
        let fs = SimFs::new(&["d"], seed);
        let f = durable_name(&fs);
        f.write_all_vectored_at(&[&blocks(1)], 0).unwrap();
        fs.fail_nth(OpKind::Sync, 1, EIO);
        assert_eq!(f.sync_all().unwrap_err().raw_os_error(), Some(EIO));
        f.sync_all().unwrap();
        assert_eq!(content(&fs), blocks(1), "still readable");
        let outcomes: HashSet<bool> = (0..20)
            .map(|s| has_block(&content(&fs.crash(s)), 0))
            .collect();
        assert_eq!(outcomes.len(), 1, "the failed sync already decided");
        if outcomes.contains(&true) {
            kept += 1;
        } else {
            lost += 1;
        }
    }
    assert!(lost > 0 && kept > 0);
}

#[test]
fn faults_hit_the_chosen_operation() {
    let fs = fs();
    let f = durable_name(&fs);
    fs.fail_nth(OpKind::Write, 2, ENOSPC);
    f.write_all_vectored_at(&[b"a"], 0).unwrap();
    assert_eq!(
        f.write_all_vectored_at(&[b"b"], 1)
            .unwrap_err()
            .raw_os_error(),
        Some(ENOSPC)
    );
    f.write_all_vectored_at(&[b"c"], 1).unwrap();
    fs.fail_always(OpKind::Create, ENOSPC);
    assert!(fs.create_new(Path::new("d/x")).is_err());
    assert!(fs.create_new(Path::new("d/x")).is_err());
}

#[test]
fn stop_after_freezes_the_disk() {
    let fs = fs();
    let f = durable_name(&fs);
    fs.stop_after(1);
    f.write_all_vectored_at(&[b"a"], 0).unwrap();
    assert!(f.sync_all().is_err());
    assert!(fs.unlink(p()).is_err());
    assert_eq!(content(&fs.process_crash()), b"a");
}

#[test]
fn counts_operations() {
    let fs = fs();
    let f = durable_name(&fs);
    f.write_all_vectored_at(&[b"a"], 0).unwrap();
    assert_eq!(fs.count(OpKind::Create), 1);
    assert_eq!(fs.count(OpKind::Sync), 1);
    assert_eq!(fs.count(OpKind::SyncDir), 1);
    assert_eq!(fs.count(OpKind::Write), 1);
    assert_eq!(fs.total_ops(), 4);
}

#[test]
fn notices_rewrites_of_synced_blocks() {
    let fs = fs();
    let f = durable_name(&fs);
    f.write_all_vectored_at(&[b"a"], 0).unwrap();
    f.write_all_vectored_at(&[b"b"], 1).unwrap();
    f.sync_all().unwrap();
    f.write_all_vectored_at(&[b"c"], BLOCK as u64).unwrap();
    assert_eq!(fs.rewritten_blocks(), 0);
    f.write_all_vectored_at(&[b"d"], 2).unwrap();
    assert_eq!(fs.rewritten_blocks(), 1);
}

#[test]
fn reports_the_configured_free_space() {
    let fs = fs();
    fs.set_free_bytes(5);
    assert_eq!(fs.free_bytes().unwrap(), 5);
}
