//! Encoding of the delete log: which records are dead and which segments are gone.

use crate::format::{BLOCK, Block, Reader, crc_matches};

const MAGIC: [u8; 4] = *b"PS3D";
const VERSION: u16 = 1;
const KIND_DELETE: u32 = 1;
const KIND_RETIRE: u32 = 2;
/// Magic, version, entry count, sequence and floor, which come before the checksum.
const CHECKED_HEAD: usize = 24;

/// Entries that fit in one block.
pub(crate) const ENTRIES_PER_BLOCK: usize = 254;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Entry {
    /// The record at this position is dead.
    Delete { segment: u64, offset: u32 },
    /// The whole segment is gone, or may go.
    Retire { segment: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogBlock {
    pub(crate) sequence: u64,
    /// Every segment id from here on has never been used.
    pub(crate) floor: u64,
    /// At most [`ENTRIES_PER_BLOCK`].
    pub(crate) entries: Vec<Entry>,
}

fn checksum(head: &[u8], rest: &[u8]) -> u32 {
    crc32c::crc32c_append(crc32c::crc32c(head), rest)
}

impl LogBlock {
    pub(crate) fn encode(&self) -> Block {
        let count = u16::try_from(self.entries.len()).unwrap_or(u16::MAX);
        let mut head = MAGIC.to_vec();
        head.extend(VERSION.to_le_bytes());
        head.extend(count.to_le_bytes());
        head.extend(self.sequence.to_le_bytes());
        head.extend(self.floor.to_le_bytes());
        // Four reserved bytes, then the entries.
        let mut rest = vec![0; 4];
        for entry in &self.entries {
            let (segment, offset, kind) = match *entry {
                Entry::Delete { segment, offset } => (segment, offset, KIND_DELETE),
                Entry::Retire { segment } => (segment, 0, KIND_RETIRE),
            };
            rest.extend(segment.to_le_bytes());
            rest.extend(offset.to_le_bytes());
            rest.extend(kind.to_le_bytes());
        }
        rest.resize(BLOCK - CHECKED_HEAD - 4, 0);
        head.extend(checksum(&head, &rest).to_le_bytes());
        let mut block = [0; BLOCK];
        for (to, from) in block.iter_mut().zip(head.into_iter().chain(rest)) {
            *to = from;
        }
        block
    }

    pub(crate) fn decode(block: &Block) -> Option<Self> {
        let mut r = Reader(block);
        let head = block.get(..CHECKED_HEAD)?;
        let known = r.array()? == MAGIC && r.u16()? == VERSION;
        let count = usize::from(r.u16()?);
        let (sequence, floor, crc) = (r.u64()?, r.u64()?, r.u32()?);
        let intact = crc_matches(crc, checksum(head, r.0));
        if !known || !intact || r.u32()? != 0 || count > ENTRIES_PER_BLOCK {
            return None;
        }
        let entries = (0..count).map(|_| {
            let (segment, offset) = (r.u64()?, r.u32()?);
            match r.u32()? {
                KIND_DELETE => Some(Entry::Delete { segment, offset }),
                KIND_RETIRE => Some(Entry::Retire { segment }),
                _ => None,
            }
        });
        Some(Self {
            entries: entries.collect::<Option<_>>()?,
            sequence,
            floor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::tests::{assert_every_bit_matters, golden};

    fn block(n: u32) -> LogBlock {
        let entry = |i: u32| match i % 3 {
            0 => Entry::Retire { segment: i.into() },
            _ => Entry::Delete {
                segment: 7,
                offset: i * 8,
            },
        };
        LogBlock {
            sequence: 9,
            floor: 12,
            entries: (0..n).map(entry).collect(),
        }
    }

    #[test]
    fn log_blocks_round_trip() {
        for n in [0, 1, 2, 254] {
            assert_eq!(LogBlock::decode(&block(n).encode()), Some(block(n)));
        }
        golden("delete_block.bin", &block(3).encode());
    }

    #[test]
    fn layout_matches_the_plan() {
        let bytes = block(2).encode();
        assert_eq!(bytes[4..8], [1, 0, 2, 0]);
        assert_eq!(
            bytes[8..24],
            [9, 0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(bytes[28..32], [0; 4]);
        assert_eq!(
            bytes[32..48],
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0]
        );
        assert_eq!(
            bytes[48..64],
            [7, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0]
        );
    }

    #[test]
    fn any_flipped_bit_in_a_log_block_is_detected() {
        assert_every_bit_matters(&block(2).encode(), |b| {
            LogBlock::decode(&b.try_into().unwrap()).is_some()
        });
        assert_eq!(LogBlock::decode(&[0; BLOCK]), None);
    }
}
