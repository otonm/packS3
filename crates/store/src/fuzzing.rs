//! Entry points for the fuzz targets in `fuzz/`. Not part of the API.
#![allow(missing_docs, reason = "not part of the API")]

use crate::deletelog::LogBlock;
use crate::format::{
    Block, Record, Seed, SegmentHeader, StoreId, Trailer, decode_footer, encode_footer,
};
use crate::index::{Index, Loc};
use crate::key::ObjectKey;
use crate::scan::scan_segment;
use crate::vfs::VfsFile;

const SEED_UUID: [u8; 16] = [7; 16];

pub fn record(data: &[u8]) {
    let seed = Seed::new(&SEED_UUID, 1);
    if let Some((record, batch)) = Record::decode_head(data, seed, 0) {
        let again = record.encode_head(seed, batch);
        assert_eq!(Record::decode_head(&again, seed, 0), Some((record, batch)));
    }
}

pub fn footer(data: &[u8]) {
    let seed = Seed::new(&SEED_UUID, 1);
    if let Some(records) = decode_footer(data, seed) {
        assert_eq!(
            decode_footer(&encode_footer(&records, seed), seed),
            Some(records)
        );
    }
}

pub fn blocks(data: &[u8]) {
    let mut block: Block = [0; 4096];
    for (to, from) in block.iter_mut().zip(data) {
        *to = *from;
    }
    let _ = StoreId::decode(&block);
    let _ = Trailer::decode(&block, Seed::new(&SEED_UUID, 1));
    if let Some(header) = SegmentHeader::decode(&block) {
        assert_eq!(SegmentHeader::decode(&header.encode()), Some(header));
    }
    if let Some(log) = LogBlock::decode(&block) {
        assert_eq!(LogBlock::decode(&log.encode()), Some(log));
    }
}

pub fn scan(file: &impl VfsFile) {
    let report = scan_segment(file, Seed::new(&SEED_UUID, 1)).unwrap_or_default();
    let ends = report.records.iter().map(|found| found.record.end());
    assert!(ends.is_sorted());
}

/// Keys, and listing from any position.
pub fn list(keys: &[String], prefix: &str, after: &str) {
    let index = Index::default();
    let loc = Loc {
        segment: 1,
        offset: 0,
        len: 0,
        mtime: 0,
    };
    let mut expected: Vec<&str> = Vec::new();
    for key in keys {
        if let Ok(parsed) = ObjectKey::new("b", key) {
            index.insert(&parsed, loc, 0);
            expected.push(key);
        }
    }
    expected.sort_unstable();
    expected.dedup();
    expected.retain(|key| key.starts_with(prefix) && *key > after);
    let page = index.list("b", prefix, after, usize::MAX);
    assert!(page.entries.iter().map(|e| &*e.key).eq(expected));
}
