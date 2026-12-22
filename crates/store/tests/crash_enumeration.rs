//! Stops short scenarios after every single disk operation, and checks what is left.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    reason = "test code"
)]

mod common;

use common::model::{Step, World, changes_at_start, check_after_crash};
use common::{Do, EIO, chunk, key, new_store, options};
use store::{Engine, Options};
use testkit::OpKind;

const SEEDS: u64 = 50;

fn put(k: &str, body: &str) -> Step {
    Step::Batch(vec![Do::Put(key(k), body.to_owned().into())])
}

fn new_chunk(n: u8, len: usize) -> Step {
    Step::Batch(vec![Do::PutNew(chunk(n), vec![n; len].into())])
}

fn delete(k: &str) -> Step {
    Step::Batch(vec![Do::Delete(vec![key(k)])])
}

fn small() -> Options {
    Options {
        segment_bytes: 24 << 10,
        log_bytes: 8 << 10,
        ..options()
    }
}

/// Stops the scenario after every disk change, then tries every kind of crash.
fn enumerate(options: &Options, steps: &[Step]) {
    let run = |stop: Option<u64>| {
        let fs = new_store(1);
        let mut world = World::new(fs, options.clone());
        if let Some(stop) = stop {
            world.fs.stop_after(stop);
        }
        let before = world.fs.changes();
        for step in steps {
            world.step(step);
        }
        let changes = world.fs.changes() - before;
        world.assert_no_rewrites();
        (world, changes)
    };
    let (world, total) = run(None);
    assert!(total > 0);
    if steps.iter().any(|step| matches!(step, Step::Compact(_))) {
        let stats = world.engine.unwrap().reader().stats();
        assert_eq!(stats.compactions, 1);
    }
    for stop in 0..=total {
        let (world, _) = run(Some(stop));
        let World { fs, model, .. } = &world;
        for seed in 0..SEEDS {
            let left = fs.crash(seed);
            // The machine also stops while the next start repairs the store.
            let during = seed % (changes_at_start(&left) + 1);
            let repairing = left.process_crash();
            repairing.stop_after(during);
            drop(Engine::open(repairing.clone(), options.clone()));
            let context = format!("stop {stop}, seed {seed}");
            check_after_crash(&left, model, options, &context);
            let context = format!("{context}, stopped again after {during}");
            check_after_crash(&repairing.crash(seed), model, options, &context);
        }
        // Only the process dies. What the next one serves must survive a machine crash.
        let left = fs.process_crash();
        for during in 0..=changes_at_start(&left) {
            let repairing = left.process_crash();
            repairing.stop_after(during);
            let mut model = model.clone();
            if let Ok(engine) = Engine::open(repairing.clone(), options.clone())
                && repairing.is_running()
            {
                model.check(&engine, true, "after a kill");
            }
            for seed in 0..5 {
                let context = format!("stop {stop}, killed, stopped after {during}, seed {seed}");
                check_after_crash(&repairing.crash(seed), &model, options, &context);
            }
        }
        check_after_crash(&left, model, options, &format!("stop {stop}, killed"));
    }
}

#[test]
fn put_replace_delete() {
    let steps = [
        put("a", "1"),
        put("b", "2"),
        put("a", "3"),
        delete("b"),
        new_chunk(1, 6000),
        delete("a"),
    ];
    enumerate(&options(), &steps);
}

#[test]
fn mixed_batches() {
    let first = vec![
        Do::Put(key("a"), "1".into()),
        Do::PutNew(chunk(1), vec![1; 9000].into()),
        Do::Put(key("b"), "2".into()),
    ];
    let second = vec![
        Do::Delete(vec![chunk(1), key("b")]),
        Do::PutNew(chunk(1), vec![2; 5000].into()),
        Do::Put(key("a"), "3".into()),
        Do::Put(key("a"), "4".into()),
    ];
    enumerate(&options(), &[Step::Batch(first), Step::Batch(second)]);
}

#[test]
fn rolling_and_unlinking_dead_segments() {
    let mut steps: Vec<Step> = (1..=4).map(|n| new_chunk(n, 9000)).collect();
    steps.push(Step::Batch(vec![Do::Delete((1..=3).map(chunk).collect())]));
    steps.push(put("a", "1"));
    enumerate(&small(), &steps);
}

#[test]
fn log_rotation() {
    let steps: Vec<Step> = ["1", "2", "3", "4", "5"].map(|body| put("a", body)).into();
    enumerate(&small(), &steps);
}

#[test]
fn restarts() {
    let steps = [
        put("a", "1"),
        Step::Restart,
        put("a", "2"),
        Step::Kill,
        put("b", "3"),
        delete("a"),
        Step::Restart,
        put("a", "4"),
    ];
    enumerate(&options(), &steps);
}

#[test]
fn failed_sync_then_delete() {
    let steps = [
        put("a", "1"),
        Step::Fail(OpKind::Sync, 1, EIO),
        put("a", "2"),
        delete("a"),
        Step::Fail(OpKind::Write, 1, EIO),
        put("b", "3"),
        put("b", "4"),
    ];
    enumerate(&options(), &steps);
}

#[test]
fn failed_log_writes() {
    let steps = [
        put("a", "1"),
        Step::Fail(OpKind::Sync, 2, EIO),
        put("a", "2"),
        new_chunk(1, 10),
        Step::Fail(OpKind::Write, 1, EIO),
        delete("a"),
        put("a", "3"),
    ];
    enumerate(&options(), &steps);
}

/// I6: the copies are complete before their sources are given up, at every moment.
#[test]
fn i6_retiring_before_output_sync_loses_data() {
    let steps = [
        new_chunk(1, 9000),
        new_chunk(2, 3000),
        put("a", "1"),
        new_chunk(3, 9000),
        Step::Batch(vec![Do::Delete(vec![chunk(1)])]),
        Step::Compact(100),
        put("a", "2"),
    ];
    enumerate(&small(), &steps);
}

#[test]
fn changes_during_compaction() {
    let steps = [
        put("a", "1"),
        put("b", "1"),
        new_chunk(1, 9000),
        new_chunk(2, 9000),
        Step::Batch(vec![Do::Delete(vec![chunk(1)])]),
        // Both small records are copied, then change in a segment with a lower number.
        Step::Compact(3),
        put("a", "2"),
        delete("b"),
        Step::Compact(100),
    ];
    enumerate(&small(), &steps);
}

/// The `n`th operation of a kind fails during the first compaction. The second one succeeds.
fn failed_compaction(op: OpKind, n: u64) {
    let steps = [
        put("a", "1"),
        Step::Restart,
        put("b", "1"),
        Step::Restart,
        put("c", "1"),
        Step::Restart,
        Step::Fail(op, n, EIO),
        Step::Compact(100),
        put("a", "2"),
        Step::Compact(100),
        delete("b"),
    ];
    enumerate(&small(), &steps);
}

#[test]
fn compaction_without_output() {
    failed_compaction(OpKind::Create, 1);
}

#[test]
fn compaction_with_a_failed_write() {
    failed_compaction(OpKind::Write, 3);
}

#[test]
fn compaction_with_a_failed_sync() {
    failed_compaction(OpKind::Sync, 3);
}
