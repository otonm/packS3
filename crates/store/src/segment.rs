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
    /// Last batch number, if the segment has no usable footer.
    pub(crate) unsealed: Option<u32>,
}

/// Reads the records of a segment. `None` if the segment has to be discarded.
pub(crate) fn load(
    vfs: &impl Vfs,
    uuid: &Uuid,
    id: u64,
    retired: &BTreeSet<u64>,
) -> Result<Option<Loaded>, OpenError> {
    let name = path(id);
    let error = || OpenError::io(name.display().to_string());
    let file = vfs.open_read(&name).map_err(error())?;
    let size = file.len().map_err(error())?;
    let seed = Seed::new(uuid, id);
    let header = read_block(&file, 0, size).map_err(error())?;
    let Some(header) = header.as_ref().and_then(SegmentHeader::decode) else {
        // Without records this is a segment whose creation was interrupted.
        let report = scan_segment(&file, seed).map_err(error())?;
        return if report.records.is_empty() {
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
    if let Some(records) = read_footer(&file, seed, size).map_err(error())? {
        return Ok(Some(Loaded {
            size,
            records,
            ..Loaded::default()
        }));
    }
    let report = scan_segment(&file, seed).map_err(error())?;
    let last_batch = report.last_batch();
    if report.damaged_areas > 0 || compacted {
        let areas = report.damaged_areas;
        tracing::error!(
            segment = id,
            areas,
            "synced data in this segment is damaged"
        );
    } else if report.torn_tail {
        tracing::info!(
            segment = id,
            "the last write to this segment was interrupted"
        );
    }
    let mut loaded = Loaded {
        size,
        unsealed: Some(last_batch),
        ..Loaded::default()
    };
    for found in report.records {
        if compacted || found.batch < last_batch {
            loaded.records.push(found.record);
        } else if found.payload_ok {
            loaded.uncertain.push(found.record);
        } else {
            let key = found.record.key.key();
            tracing::warn!(segment = id, key, "dropped an incomplete record");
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

fn read_footer(file: &impl VfsFile, seed: Seed, size: u64) -> io::Result<Option<Vec<Record>>> {
    let Some(trailer_offset) = size.checked_sub(BLOCK_U64) else {
        return Ok(None);
    };
    let block = read_block(file, trailer_offset, size)?;
    let Some(trailer) = block.and_then(|block| Trailer::decode(&block, seed)) else {
        return Ok(None);
    };
    if trailer.footer_offset.saturating_add(trailer.footer_len) > trailer_offset {
        return Ok(None);
    }
    let mut footer = vec![0; usize::try_from(trailer.footer_len).map_err(io::Error::other)?];
    file.read_exact_at(&mut footer, trailer.footer_offset)?;
    let records = decode_footer(&footer, seed);
    Ok(records.filter(|r| u32::try_from(r.len()) == Ok(trailer.entries)))
}
