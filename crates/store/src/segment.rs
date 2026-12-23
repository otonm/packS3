//! Segment files as a whole: names, creating, sealing and loading.

use crate::error::OpenError;
use crate::format::{
    BLOCK, Block, Kind, Record, Seed, SegmentHeader, Trailer, Uuid, align, decode_footer,
    encode_footer,
};
use crate::scan::scan_segment;
use crate::vfs::{Vfs, VfsFile};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) const DIR: &str = "segments";
pub(crate) const BLOCK_U64: u64 = 4096;
pub(crate) static ZEROS: Block = [0; BLOCK];

pub(crate) fn path(id: u64) -> PathBuf {
    Path::new(DIR).join(format!("{id:010}.seg"))
}

/// Number of a file named `<10 digits>.<extension>`.
pub(crate) fn number(name: &std::ffi::OsStr, extension: &str) -> Option<u64> {
    let digits = name.to_str()?.strip_suffix(extension)?.strip_suffix('.')?;
    let valid = digits.len() == 10 && digits.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| digits.parse().ok())?
}

/// Creates a segment file with a durable name and header.
pub(crate) fn create<V: Vfs>(vfs: &V, header: &SegmentHeader) -> io::Result<V::File> {
    let file = vfs.create_new(&path(header.id))?;
    file.write_all_vectored_at(&[&header.encode()], 0)?;
    file.sync_all()?;
    vfs.sync_dir(Path::new(DIR))?;
    Ok(file)
}

/// Writes footer and trailer after `end`. Returns the new length.
pub(crate) fn seal(
    file: &impl VfsFile,
    seed: Seed,
    end: u64,
    records: &[Record],
    last_batch: u32,
) -> io::Result<u64> {
    let footer = encode_footer(records, seed);
    let footer_offset = align(end, BLOCK_U64);
    let footer_len = u64::try_from(footer.len()).map_err(io::Error::other)?;
    let trailer_offset = align(footer_offset.saturating_add(footer_len), BLOCK_U64);
    let padding = footer
        .len()
        .next_multiple_of(BLOCK)
        .saturating_sub(footer.len());
    let trailer = Trailer {
        footer_offset,
        footer_len,
        entries: u32::try_from(records.len()).map_err(io::Error::other)?,
        last_batch,
    };
    let padding = ZEROS.get(..padding).unwrap_or_default();
    file.write_all_vectored_at(&[&footer, padding, &trailer.encode(seed)], footer_offset)?;
    file.sync_all()?;
    Ok(trailer_offset.saturating_add(BLOCK_U64))
}

/// What a segment file holds.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    pub(crate) size: u64,
    /// Records known to be durable.
    pub(crate) records: Vec<Record>,
    /// Intact records of the final batch of an unsealed segment. The process may have died before
    /// syncing them, in which case they are readable without being on disk.
    pub(crate) uncertain: Vec<Record>,
    /// Part of the segment is damaged or cannot be read. The missing records may come back, for
    /// example with a repaired disk, so the file must not be removed just because it looks empty.
    pub(crate) incomplete: bool,
    /// Incomplete, or without the footer it once had.
    pub(crate) damaged: bool,
    /// Whether the segment ends with something invalid. Normal after a crash.
    pub(crate) cut_off: bool,
    /// Incomplete records of the final batch.
    pub(crate) dropped: Vec<Record>,
    /// Last batch number, if the segment has no usable footer.
    pub(crate) unsealed: Option<u32>,
}

/// Reads the records of a segment. `None` if the segment has to be discarded.
pub(crate) fn load(
    vfs: &impl Vfs,
    uuid: &Uuid,
    id: u64,
    retired: &BTreeSet<u64>,
    floor: u64,
) -> Result<Option<Loaded>, OpenError> {
    let name = path(id);
    let error = || OpenError::io(name.display().to_string());
    let file = vfs.open_read(&name).map_err(error())?;
    let size = file.len().map_err(error())?;
    let seed = Seed::new(uuid, id);
    let header = read_block(&file, 0, size).map_err(error())?;
    let Some(header) = header.as_ref().and_then(SegmentHeader::decode) else {
        // Without records this is a segment whose creation was interrupted, unless the log says
        // that its creation was completed.
        let report = scan_segment(&file, seed).map_err(error())?;
        let unused = report.records.is_empty() && report.unreadable_blocks == 0 && id >= floor;
        return if unused {
            Ok(None)
        } else {
            Err(OpenError::DamagedSegment(id))
        };
    };
    if header.uuid != *uuid || header.id != id {
        return Err(OpenError::DamagedSegment(id));
    }
    let compacted = match &header.kind {
        Kind::Normal => false,
        // The output counts only once all its sources were retired, which happens in one step.
        Kind::Compacted { sources } if sources.iter().all(|s| retired.contains(s)) => true,
        Kind::Compacted { .. } => return Ok(None),
    };
    let trailer = read_trailer(&file, seed, size);
    let footer = trailer
        .as_ref()
        .and_then(|trailer| read_footer(&file, seed, size, trailer));
    if let Some(records) = footer {
        return Ok(Some(Loaded {
            size,
            records,
            ..Loaded::default()
        }));
    }
    // A trailer is only written once every batch was synced.
    let all_durable = compacted || trailer.is_some();
    let report = scan_segment(&file, seed).map_err(error())?;
    let last_batch = report.last_batch();
    let incomplete = report.damaged_areas > 0 || report.unreadable_blocks > 0;
    let damaged = incomplete || all_durable;
    if damaged {
        let (areas, unreadable) = (report.damaged_areas, report.unreadable_blocks);
        tracing::error!(
            segment = id,
            areas,
            unreadable,
            "this segment is damaged: some objects may be lost. Verify the datastore in PBS, and make a new backup in Home Assistant"
        );
    } else if report.torn_tail {
        tracing::info!(
            segment = id,
            "the last write to this segment was interrupted, which is normal after a crash"
        );
    }
    if report.records.is_empty() && !damaged {
        return Ok(None);
    }
    let mut loaded = Loaded {
        size,
        incomplete,
        damaged,
        cut_off: report.torn_tail,
        unsealed: Some(last_batch),
        ..Loaded::default()
    };
    for found in report.records {
        if all_durable || found.batch < last_batch {
            loaded.records.push(found.record);
        } else if found.payload_ok {
            loaded.uncertain.push(found.record);
        } else {
            let key = found.record.key.key();
            tracing::warn!(
                segment = id,
                key,
                "left out an object that was not written completely (normal after a crash, otherwise damage)"
            );
            loaded.dropped.push(found.record);
        }
    }
    Ok(Some(loaded))
}

fn read_block(file: &impl VfsFile, offset: u64, size: u64) -> io::Result<Option<Block>> {
    if offset.saturating_add(BLOCK_U64) > size {
        return Ok(None);
    }
    let mut block = ZEROS;
    file.read_exact_at(&mut block, offset)?;
    Ok(Some(block))
}

/// The trailer, if the segment was sealed and the trailer is intact.
fn read_trailer(file: &impl VfsFile, seed: Seed, size: u64) -> Option<Trailer> {
    let block = read_block(file, size.checked_sub(BLOCK_U64)?, size).ok()??;
    Trailer::decode(&block, seed)
}

/// The records of a segment according to its footer, if there is one and it is intact.
pub(crate) fn sealed_records(file: &impl VfsFile, seed: Seed) -> io::Result<Option<Vec<Record>>> {
    let size = file.len()?;
    let trailer = read_trailer(file, seed, size);
    Ok(trailer.and_then(|trailer| read_footer(file, seed, size, &trailer)))
}

/// The records of a sealed segment, if the footer is intact.
fn read_footer(
    file: &impl VfsFile,
    seed: Seed,
    size: u64,
    trailer: &Trailer,
) -> Option<Vec<Record>> {
    if trailer.footer_offset.checked_add(trailer.footer_len)? > size {
        return None;
    }
    let mut footer = vec![0; usize::try_from(trailer.footer_len).ok()?];
    file.read_exact_at(&mut footer, trailer.footer_offset)
        .ok()?;
    let records = decode_footer(&footer, seed)?;
    (u32::try_from(records.len()) == Ok(trailer.entries)).then_some(records)
}
