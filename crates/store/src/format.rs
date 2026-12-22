//! Encoding and decoding of segment files and the `STORE` file. See section 4 of the design.
//!
//! Decoders return `None` for anything that is not exactly right. They never panic.

use crate::key::{MAX_KEY_LEN, ObjectKey};

/// Unit of alignment and of torn writes.
pub(crate) const BLOCK: usize = 4096;
pub(crate) const RECORD_HEADER: usize = 32;
/// Largest payload of one record.
pub(crate) const MAX_PAYLOAD: u32 = 256 << 20;
/// Most sources one compaction can replace: their retirements must fit in one delete-log block.
pub(crate) const MAX_SOURCES: usize = 254;
/// Longest stored key: the longest bucket name S3 allows, NUL, and the key.
pub(crate) const MAX_STORED_KEY: usize = 63 + 1 + MAX_KEY_LEN;

pub(crate) type Block = [u8; BLOCK];
pub(crate) type Uuid = [u8; 16];

const STORE_MAGIC: &[u8; 8] = b"PBSS3ST1";
const SEGMENT_MAGIC: &[u8; 8] = b"PBSS3SG1";
const FOOTER_MAGIC: &[u8; 8] = b"PBSS3FT1";
const TRAILER_MAGIC: &[u8; 8] = b"PBSS3TR1";
pub(crate) const RECORD_MAGIC: [u8; 4] = *b"PS3R";

/// Contents of the `STORE` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreId {
    pub(crate) uuid: Uuid,
    pub(crate) created: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Normal,
    /// Output of a compaction that replaces these segments.
    Compacted {
        sources: Vec<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentHeader {
    pub(crate) id: u64,
    pub(crate) uuid: Uuid,
    pub(crate) kind: Kind,
    pub(crate) created: u64,
}

/// Everything about a record except its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) key: ObjectKey,
    pub(crate) offset: u32,
    pub(crate) payload_len: u32,
    pub(crate) mtime: u32,
    pub(crate) payload_crc: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Trailer {
    pub(crate) footer_offset: u64,
    pub(crate) footer_len: u64,
    pub(crate) entries: u32,
    pub(crate) last_batch: u32,
}

/// Ties checksums to one segment of one store, so that bytes from elsewhere never look valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seed(u32);

impl Seed {
    pub(crate) fn new(uuid: &Uuid, segment: u64) -> Self {
        unimplemented!()
    }
}

impl Record {
    /// Offset of the payload in the segment.
    pub(crate) fn payload_offset(&self) -> u64 {
        unimplemented!()
    }

    /// First byte after the payload.
    pub(crate) fn end(&self) -> u64 {
        unimplemented!()
    }

    /// Header and key, to be followed by the payload.
    pub(crate) fn encode_head(&self, seed: Seed, batch: u32) -> Vec<u8> {
        unimplemented!()
    }

    /// Reads header and key from the start of `buf`, which was read at `offset`. Also returns the
    /// batch number.
    pub(crate) fn decode_head(buf: &[u8], seed: Seed, offset: u64) -> Option<(Self, u32)> {
        unimplemented!()
    }
}

impl StoreId {
    pub(crate) fn encode(&self) -> Block {
        unimplemented!()
    }
    pub(crate) fn decode(block: &Block) -> Option<Self> {
        unimplemented!()
    }
}

impl SegmentHeader {
    pub(crate) fn seed(&self) -> Seed {
        Seed::new(&self.uuid, self.id)
    }
    pub(crate) fn encode(&self) -> Block {
        unimplemented!()
    }
    pub(crate) fn decode(block: &Block) -> Option<Self> {
        unimplemented!()
    }
}

impl Trailer {
    pub(crate) fn encode(&self, seed: Seed) -> Block {
        unimplemented!()
    }
    pub(crate) fn decode(block: &Block, seed: Seed) -> Option<Self> {
        unimplemented!()
    }
}

pub(crate) fn encode_footer(records: &[Record], seed: Seed) -> Vec<u8> {
    unimplemented!()
}

pub(crate) fn decode_footer(bytes: &[u8], seed: Seed) -> Option<Vec<Record>> {
    unimplemented!()
}

/// Rounds up to a multiple of `unit`, which must be a power of two.
pub(crate) fn align(offset: u64, unit: u64) -> u64 {
    unimplemented!()
}

#[cfg(test)]
#[path = "format_tests.rs"]
pub(crate) mod tests;
