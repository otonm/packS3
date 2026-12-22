//! Random histories with crashes and faults, compared with a model.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    reason = "test code"
)]

mod common;

use bytes::Bytes;
use common::model::{Step, World, check_after_crash};
use common::{Do, EIO, ENOSPC, chunk, key, new_store, options};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use store::{ObjectKey, Options};
use testkit::OpKind;

fn any_key() -> impl Strategy<Value = ObjectKey> {
    prop_oneof![
        (0..4_u8).prop_map(chunk),
        prop_oneof![Just("a"), Just("ds/.in-use"), Just("ds/.cnt/x")].prop_map(key),
    ]
}

fn any_body() -> impl Strategy<Value = Bytes> {
    let len = prop_oneof![4 => 0..200_usize, 2 => 3000..9000_usize, 1 => 15_000..20_000_usize];
    (any::<u8>(), len).prop_map(|(byte, len)| vec![byte; len].into())
}

fn any_op() -> impl Strategy<Value = Do> {
    prop_oneof![
        3 => (any_key(), any_body()).prop_map(|(k, b)| Do::Put(k, b)),
        3 => (any_key(), any_body()).prop_map(|(k, b)| Do::PutNew(k, b)),
        2 => proptest::collection::vec(any_key(), 1..4).prop_map(Do::Delete),
    ]
}

fn any_step(faults: bool) -> impl Strategy<Value = Step> {
    let op = prop_oneof![
        3 => Just(OpKind::Write),
        3 => Just(OpKind::Sync),
        1 => Just(OpKind::Create),
        1 => Just(OpKind::SyncDir),
        1 => Just(OpKind::Unlink),
    ];
    let fault = (op, 1..5_u64, prop_oneof![Just(EIO), Just(ENOSPC)]);
    prop_oneof![
        12 => proptest::collection::vec(any_op(), 1..5).prop_map(Step::Batch),
        1 => Just(Step::Restart),
        1 => Just(Step::Kill),
        1 => any::<u64>().prop_map(Step::PowerOff),
        4 => (1..12_u8).prop_map(Step::Compact),
        if faults { 4 } else { 0 } => fault.prop_map(|(op, n, errno)| Step::Fail(op, n, errno)),
    ]
}

fn config() -> ProptestConfig {
    let cases = std::env::var("MODEL_CASES")
        .ok()
        .and_then(|n| n.parse().ok());
    ProptestConfig {
        cases: cases.unwrap_or(2000),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "tests/model.proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

/// Runs the steps, stopping the disk in the middle of what follows step `stop_at`.
fn run(seed: u64, steps: &[Step], stop_at: usize, stop_after: u64) {
    let options = Options {
        segment_bytes: 32 << 10,
        segment_records: 12,
        log_bytes: 12 << 10,
        ..options()
    };
    let mut world = World::new(new_store(seed), options.clone());
    for (i, step) in steps.iter().enumerate() {
        if i == stop_at {
            world.fs.stop_after(stop_after);
        }
        world.step(step);
    }
    world.assert_no_rewrites();
    check_after_crash(
        &world.fs.crash(seed),
        &world.model,
        &options,
        "machine crash at the end",
    );
    check_after_crash(
        &world.fs.process_crash(),
        &world.model,
        &options,
        "killed at the end",
    );
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn matches_model(
        seed: u64,
        steps in proptest::collection::vec(any_step(false), 1..25),
        stop_at in 0..30_usize,
        stop_after in 0..12_u64,
    ) {
        run(seed, &steps, stop_at, stop_after);
    }

    #[test]
    fn matches_model_with_faults(
        seed: u64,
        steps in proptest::collection::vec(any_step(true), 1..25),
        stop_at in 0..30_usize,
        stop_after in 0..12_u64,
    ) {
        run(seed, &steps, stop_at, stop_after);
    }
}
