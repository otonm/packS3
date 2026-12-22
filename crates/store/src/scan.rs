//! Finds the records of a segment without its footer.

use crate::format::Record;
use crate::format::Seed;
use crate::vfs::VfsFile;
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
    /// Whether the end of the segment was cut off by a crash.
    pub(crate) torn_tail: bool,
}

impl ScanReport {
    pub(crate) fn last_batch(&self) -> u32 {
        self.records.last().map_or(0, |found| found.batch)
    }
}

/// Scans everything after the segment header.
pub(crate) fn scan_segment(file: &impl VfsFile, seed: Seed) -> io::Result<ScanReport> {
    unimplemented!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::tests::{record, seed};
    use crate::format::{BLOCK, align};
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
                torn_tail: true
            }
        );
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
        assert_eq!(scan(&bytes).records, all);
    }
}
