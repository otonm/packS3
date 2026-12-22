//! Encoding of the delete log: which records are dead and which segments are gone.

use crate::format::{BLOCK, Block};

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

impl LogBlock {
    pub(crate) fn encode(&self) -> Block {
        unimplemented!()
    }
    pub(crate) fn decode(block: &Block) -> Option<Self> {
        unimplemented!()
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
    fn any_flipped_bit_in_a_log_block_is_detected() {
        assert_every_bit_matters(&block(2).encode(), |b| {
            LogBlock::decode(&b.try_into().unwrap()).is_some()
        });
        assert_eq!(LogBlock::decode(&[0; BLOCK]), None);
    }
}
