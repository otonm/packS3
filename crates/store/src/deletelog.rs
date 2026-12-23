//! Encoding of the delete log: which records are dead and which segments are gone.

use crate::format::{BLOCK, Block, Reader};
use crate::vfs::{Vfs, VfsFile};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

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
        let intact = crc == checksum(head, r.0);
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

pub(crate) const DIR: &str = "deletes";

pub(crate) fn path(generation: u64) -> PathBuf {
    Path::new(DIR).join(format!("{generation:010}.log"))
}

/// The generation that entries are added to.
pub(crate) struct LogFile<F> {
    file: F,
    pub(crate) generation: u64,
    pub(crate) len: u64,
}

impl<F: VfsFile> LogFile<F> {
    /// Starts a generation. Its name and entries are durable when this returns.
    pub(crate) fn create<V: Vfs<File = F>>(
        vfs: &V,
        generation: u64,
        blocks: &[u8],
    ) -> io::Result<Self> {
        let file = vfs.create_new(&path(generation))?;
        let mut log = Self {
            file,
            generation,
            len: 0,
        };
        log.append(blocks)?;
        vfs.sync_dir(Path::new(DIR))?;
        Ok(log)
    }

    /// Adds blocks and syncs. After an error, this file must not be written again.
    pub(crate) fn append(&mut self, blocks: &[u8]) -> io::Result<()> {
        self.file.write_all_vectored_at(&[blocks], self.len)?;
        self.file.sync_all()?;
        let added = u64::try_from(blocks.len()).map_err(io::Error::other)?;
        self.len = self.len.saturating_add(added);
        Ok(())
    }
}

/// Encodes entries into as many blocks as needed, at least one.
pub(crate) fn encode_blocks(entries: &[Entry], floor: u64, sequence: &mut u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = entries;
    loop {
        let (now, later) = rest.split_at(rest.len().min(ENTRIES_PER_BLOCK));
        *sequence = sequence.saturating_add(1);
        let block = LogBlock {
            sequence: *sequence,
            floor,
            entries: now.to_vec(),
        };
        out.extend(block.encode());
        rest = later;
        if rest.is_empty() {
            return out;
        }
    }
}

/// What all generations together say.
#[derive(Debug, Default)]
pub(crate) struct LogState {
    pub(crate) dead: BTreeMap<u64, BTreeSet<u32>>,
    pub(crate) retired: BTreeSet<u64>,
    pub(crate) floor: u64,
    pub(crate) sequence: u64,
    /// Number of damaged areas. Their entries are lost.
    pub(crate) damaged: u32,
    /// Whether a generation ends with something invalid. Normal after a crash.
    pub(crate) cut_off: bool,
}

impl LogState {
    pub(crate) fn read(&mut self, file: &impl VfsFile, generation: u64) -> io::Result<()> {
        let mut invalid = false;
        let mut offset = 0_u64;
        let len = file.len()?;
        while let Some(end) = offset.checked_add(4096).filter(|end| *end <= len) {
            let mut block = [0; BLOCK];
            file.read_exact_at(&mut block, offset)?;
            offset = end;
            let Some(block) = LogBlock::decode(&block) else {
                invalid = true;
                continue;
            };
            if std::mem::take(&mut invalid) {
                self.damaged = self.damaged.saturating_add(1);
                tracing::error!(
                    generation,
                    offset,
                    "part of the delete log is damaged: deleted objects may come back"
                );
            }
            self.floor = self.floor.max(block.floor);
            self.sequence = self.sequence.max(block.sequence);
            for entry in block.entries {
                match entry {
                    Entry::Delete { segment, offset } => {
                        self.dead.entry(segment).or_default().insert(offset);
                    }
                    Entry::Retire { segment } => {
                        self.retired.insert(segment);
                    }
                }
            }
        }
        if invalid {
            self.cut_off = true;
            tracing::warn!(
                generation,
                "the end of the delete log is incomplete (normal after a crash, otherwise damage)"
            );
        }
        Ok(())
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
        assert_eq!(LogBlock::decode(&block(255).encode()), None);
    }
}
