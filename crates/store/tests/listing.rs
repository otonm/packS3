//! Listing works from memory alone.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

mod common;

use common::{Do, batch, key, new_store};
use store::{Engine, Options};

#[test]
fn listing_500_000_chunks_does_no_disk_io() {
    const CHUNKS: u32 = 500_000;
    let fs = new_store(1);
    let mut engine = Engine::open(fs.clone(), Options::default()).unwrap();
    let chunk = |n: u32| {
        // In random order, like hashes.
        let hex = format!("{:08x}", n.wrapping_mul(0x9E37_79B1)).repeat(8);
        Do::PutNew(key(&format!("ds/.chunks/{}/{hex}", &hex[..4])), "x".into())
    };
    for from in (0..CHUNKS).step_by(10_000) {
        batch(&mut engine, (from..from + 10_000).map(chunk).collect());
    }
    let before = fs.total_ops();
    let mut after = String::new();
    let mut count = 0;
    loop {
        let page = engine.reader().list("b", "ds/", &after, 1000);
        assert!(page.entries.is_sorted_by(|a, b| a.key < b.key));
        count += page.entries.len();
        if !page.truncated {
            break;
        }
        after.clone_from(&page.entries.last().unwrap().key);
    }
    assert_eq!(count, 500_000);
    assert_eq!(fs.total_ops(), before);
}
