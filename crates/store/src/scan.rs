//! Finds the records of a segment without its footer.

use crate::format::{BLOCK, MAX_STORED_KEY, RECORD_HEADER, RECORD_MAGIC, Record, Seed, align};
use crate::vfs::VfsFile;
use std::collections::BTreeSet;
use std::io;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub(crate) record: Record,
    pub(crate) batch: u32,
    /// Whether the payload matches its checksum.
    pub(crate) payload_ok: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanReport {
    /// In file order.
    pub(crate) records: Vec<Found>,
    /// Number of areas that had been synced but no longer hold valid records.
    pub(crate) damaged_areas: u32,
    /// Number of 4 KiB blocks the disk could not read. They count as holding zeros.
    pub(crate) unreadable_blocks: usize,
    /// Whether the end of the segment was cut off by a crash.
    pub(crate) torn_tail: bool,
}

impl ScanReport {
    pub(crate) fn last_batch(&self) -> u32 {
        self.records.last().map_or(0, |found| found.batch)
    }
}

const BLOCK_U64: u64 = 4096;
const WINDOW: usize = 1 << 20;
/// With more unreadable blocks than this, the disk has a bigger problem than a bad sector.
const MAX_UNREADABLE: usize = 256;

/// An area without valid records, followed by a valid one.
struct Gap {
    start: u64,
    batch_before: u32,
    batch_after: u32,
}

impl Gap {
    /// Whether the lost data had been synced. A batch is only written once the one before it was
    /// synced, so everything except the last batch was.
    fn was_synced(&self, last_batch: u32) -> bool {
        // A new batch starts on a block boundary, so a gap elsewhere belongs to the old one.
        let tail_of_earlier =
            self.batch_after > self.batch_before && !self.start.is_multiple_of(BLOCK_U64);
        let whole_batch_lost = self.batch_after > self.batch_before.saturating_add(1);
        self.batch_after < last_batch || tail_of_earlier || whole_batch_lost
    }
}

/// Reads a file through a buffer that moves forward.
struct Window<'a, F> {
    file: &'a F,
    file_len: u64,
    start: u64,
    buf: Vec<u8>,
    unreadable: BTreeSet<u64>,
}

impl<'a, F: VfsFile> Window<'a, F> {
    fn new(file: &'a F) -> io::Result<Self> {
        Ok(Self {
            file,
            file_len: file.len()?,
            start: 0,
            buf: Vec::new(),
            unreadable: BTreeSet::new(),
        })
    }

    /// Up to `len` bytes at `pos`, fewer only at the end of the file.
    fn at(&mut self, pos: u64, len: usize) -> io::Result<&[u8]> {
        let available = usize::try_from(self.file_len.saturating_sub(pos)).unwrap_or(usize::MAX);
        let len = len.min(available);
        let buffered = |this: &Self| {
            let from = usize::try_from(pos.checked_sub(this.start)?).ok()?;
            let range = from..from.checked_add(len)?;
            this.buf.get(range.clone()).map(|_| range)
        };
        let range = if let Some(range) = buffered(self) {
            range
        } else {
            self.buf.resize(len.max(WINDOW).min(available), 0);
            self.start = pos;
            if self.file.read_exact_at(&mut self.buf, pos).is_err() {
                self.fill_by_block(pos)?;
            }
            0..len
        };
        Ok(self.buf.get(range).unwrap_or_default())
    }

    /// Fills the buffer again block by block, with zeros for blocks that cannot be read.
    fn fill_by_block(&mut self, pos: u64) -> io::Result<()> {
        let mut rest = self.buf.as_mut_slice();
        let mut pos = pos;
        while !rest.is_empty() {
            let boundary = align(pos.saturating_add(1), BLOCK_U64);
            let len = usize::try_from(boundary.saturating_sub(pos)).unwrap_or(BLOCK);
            let (part, later) = rest.split_at_mut(len.min(rest.len()));
            if let Err(error) = self.file.read_exact_at(part, pos) {
                part.fill(0);
                self.unreadable.insert(boundary);
                if self.unreadable.len() > MAX_UNREADABLE {
                    self.buf.clear();
                    return Err(error);
                }
            }
            pos = boundary;
            rest = later;
        }
        Ok(())
    }

    fn is_zero(&mut self, from: u64, to: u64) -> io::Result<bool> {
        let len = usize::try_from(to.saturating_sub(from)).unwrap_or(BLOCK);
        Ok(self.at(from, len)?.iter().all(|byte| *byte == 0))
    }

    fn record_at(&mut self, pos: u64, seed: Seed) -> io::Result<Option<Found>> {
        if self.at(pos, RECORD_MAGIC.len())? != RECORD_MAGIC {
            return Ok(None);
        }
        let head = self.at(pos, RECORD_HEADER + MAX_STORED_KEY)?;
        let Some((record, batch)) = Record::decode_head(head, seed, pos) else {
            return Ok(None);
        };
        if record.end() > self.file_len {
            return Ok(None);
        }
        let mut crc = 0;
        let mut from = record.payload_offset();
        while from < record.end() {
            let left = usize::try_from(record.end().saturating_sub(from)).unwrap_or(WINDOW);
            let part = self.at(from, left.min(WINDOW))?;
            crc = crc32c::crc32c_append(crc, part);
            from = from.saturating_add(part.len().try_into().unwrap_or(u64::MAX));
        }
        Ok(Some(Found {
            payload_ok: crc == record.payload_crc,
            record,
            batch,
        }))
    }
}

/// Scans everything after the segment header.
pub(crate) fn scan_segment(file: &impl VfsFile, seed: Seed) -> io::Result<ScanReport> {
    let mut window = Window::new(file)?;
    let mut report = ScanReport::default();
    let mut gaps = Vec::new();
    let mut gap = None;
    let mut pos = BLOCK_U64;
    while pos < window.file_len {
        if let Some(found) = window.record_at(pos, seed)? {
            if let Some(start) = gap.take() {
                gaps.push(Gap {
                    start,
                    batch_before: report.last_batch(),
                    batch_after: found.batch,
                });
            }
            pos = align(found.record.end(), 8);
            report.records.push(found);
            continue;
        }
        if gap.is_none() {
            let boundary = align(pos, BLOCK_U64);
            if boundary > pos && window.is_zero(pos, boundary)? {
                pos = boundary;
                continue;
            }
            gap = Some(pos);
        }
        pos = pos.saturating_add(8);
    }
    let last = report.last_batch();
    let damaged = gaps.iter().filter(|gap| gap.was_synced(last)).count();
    report.damaged_areas = damaged.try_into().unwrap_or(u32::MAX);
    report.unreadable_blocks = window.unreadable.len();
    report.torn_tail = gap.is_some() || damaged < gaps.len();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::tests::{record, seed};
    use crate::format::{BLOCK, align};
    use crate::key::ObjectKey;
    use crate::realfs::RealFs;
    use crate::vfs::Vfs;
    use std::path::Path;

    /// A segment image: a blank header block, then batches of payloads.
    fn image(batches: &[&[&[u8]]]) -> (Vec<u8>, Vec<Found>) {
        let mut bytes = vec![0; BLOCK];
        let mut all = Vec::new();
        for (batch, payloads) in (1..).zip(batches) {
            for payload in *payloads {
                let offset = bytes.len().next_multiple_of(8);
                bytes.resize(offset, 0);
                let r = record(
                    &format!("k{}", all.len()),
                    offset.try_into().unwrap(),
                    payload,
                );
                bytes.extend(r.encode_head(seed(), batch));
                bytes.extend(*payload);
                all.push(Found {
                    record: r,
                    batch,
                    payload_ok: true,
                });
            }
            bytes.resize(bytes.len().next_multiple_of(BLOCK), 0);
        }
        (bytes, all)
    }

    fn scan(bytes: &[u8]) -> ScanReport {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s"), bytes).unwrap();
        let file = RealFs::new(dir.path()).open_read(Path::new("s")).unwrap();
        scan_segment(&file, seed()).unwrap()
    }

    fn start(found: &Found) -> usize {
        found.record.offset.try_into().unwrap()
    }

    #[test]
    fn finds_all_records_and_zero_padding_is_not_damage() {
        let big = vec![7; 9 << 20];
        let (bytes, all) = image(&[&[b"a", b"", &big], &[&[1; 5000]], &[b"c", b"d"]]);
        let report = scan(&bytes);
        assert_eq!(
            report,
            ScanReport {
                records: all,
                damaged_areas: 0,
                unreadable_blocks: 0,
                torn_tail: false
            }
        );
        assert_eq!(report.last_batch(), 3);
        assert_eq!(align(bytes.len() as u64, 4096), bytes.len() as u64);
    }

    #[test]
    fn empty_segments_have_no_records() {
        assert_eq!(scan(&[0; BLOCK]), ScanReport::default());
        assert_eq!(scan(&[]), ScanReport::default());
    }

    #[test]
    fn scan_finds_records_after_damaged_header_in_same_batch() {
        let (mut bytes, mut all) = image(&[&[b"a", &[5; 9000], b"c", b"d"], &[b"e"]]);
        bytes[start(&all[1])] ^= 1;
        all.remove(1);
        assert_eq!(
            scan(&bytes),
            ScanReport {
                records: all,
                damaged_areas: 1,
                unreadable_blocks: 0,
                torn_tail: false
            }
        );
    }

    #[test]
    fn damaged_payload_keeps_its_record() {
        let (mut bytes, mut all) = image(&[&[b"a", &[5; 9000], b"c"]]);
        bytes[start(&all[1]) + 5000] ^= 1;
        all[1].payload_ok = false;
        assert_eq!(
            scan(&bytes),
            ScanReport {
                records: all,
                damaged_areas: 0,
                unreadable_blocks: 0,
                torn_tail: false
            }
        );
    }

    #[test]
    fn torn_final_batch_is_not_damage() {
        let (bytes, all) = image(&[&[b"a"], &[b"b", &[5; 9000], b"d"]]);
        // The first block of the final batch is lost, the rest is there.
        let mut lost = bytes.clone();
        lost[2 * BLOCK..3 * BLOCK].fill(0);
        let expected = vec![all[0].clone(), all[3].clone()];
        assert_eq!(
            scan(&lost),
            ScanReport {
                records: expected,
                damaged_areas: 0,
                unreadable_blocks: 0,
                torn_tail: true
            }
        );
        // The final batch is cut off in the middle of a payload.
        let report = scan(&bytes[..3 * BLOCK]);
        assert_eq!(
            report,
            ScanReport {
                records: all[..2].to_vec(),
                damaged_areas: 0,
                unreadable_blocks: 0,
                torn_tail: true
            }
        );
    }

    #[test]
    fn position_of_a_hole_tells_whether_it_was_synced() {
        let report = |all: Vec<Found>, damaged_areas, torn_tail| ScanReport {
            records: all,
            damaged_areas,
            unreadable_blocks: 0,
            torn_tail,
        };
        // Inside the final batch, which may never have been synced.
        let (mut bytes, mut all) = image(&[&[b"a"], &[b"b", b"c", b"d"]]);
        bytes[start(&all[2])] ^= 1;
        all.remove(2);
        assert_eq!(scan(&bytes), report(all, 0, true));
        // At the end of the batch before it, which was synced.
        let (mut bytes, mut all) = image(&[&[b"a", b"b"], &[b"c"]]);
        bytes[start(&all[1])] ^= 1;
        all.remove(1);
        assert_eq!(scan(&bytes), report(all, 1, false));
    }

    #[test]
    fn finds_the_longest_key_and_a_record_that_ends_with_the_file() {
        let key = ObjectKey::new(&"b".repeat(63), &"k".repeat(1024)).unwrap();
        let mut r = record("x", 4096, b"end");
        r.key = key;
        let head = r.encode_head(seed(), 1);
        let bytes = [&[0; BLOCK], &*head, b"end"].concat();
        let found = scan(&bytes);
        assert_eq!(found.records.len(), 1);
        assert_eq!(found.records[0].record, r);
        // One byte less, and the record is incomplete.
        assert_eq!(scan(&bytes[..bytes.len() - 1]).records, []);
    }

    #[test]
    fn hole_before_a_later_batch_is_damage() {
        let (mut bytes, all) = image(&[&[b"a"], &[b"b"], &[b"c"], &[b"d"]]);
        bytes[2 * BLOCK..3 * BLOCK].fill(0);
        let expected = vec![all[0].clone(), all[2].clone(), all[3].clone()];
        assert_eq!(
            scan(&bytes),
            ScanReport {
                records: expected,
                damaged_areas: 1,
                unreadable_blocks: 0,
                torn_tail: false
            }
        );
    }

    #[test]
    fn record_copy_inside_payload_is_ignored() {
        let (inner, _) = image(&[&[b"x"]]);
        let copy = &inner[BLOCK..];
        let (mut bytes, mut all) = image(&[&[copy], &[b"b"]]);
        // Damage the outer header, so that the scan searches through the payload.
        bytes[start(&all[0])] ^= 1;
        all.remove(0);
        assert_eq!(
            scan(&bytes),
            ScanReport {
                records: all,
                damaged_areas: 1,
                unreadable_blocks: 0,
                torn_tail: false
            }
        );
    }
}
