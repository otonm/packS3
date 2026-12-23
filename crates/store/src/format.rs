//! Encoding and decoding of segment files and the `STORE` file.
//!
//! Decoders return `None` for anything that is not exactly right. They never panic.

use crate::key::{MAX_BUCKET_LEN, MAX_KEY_LEN, ObjectKey};

/// Unit of alignment and of torn writes.
pub(crate) const BLOCK: usize = 4096;
pub(crate) const RECORD_HEADER: usize = 32;
/// Largest payload of one record.
pub(crate) const MAX_PAYLOAD: u32 = 256 << 20;
/// Most sources one compaction can replace: their retirements must fit in one delete-log block.
pub(crate) const MAX_SOURCES: usize = 254;
/// Longest stored key: bucket, NUL, key.
pub(crate) const MAX_STORED_KEY: usize = MAX_BUCKET_LEN + 1 + MAX_KEY_LEN;

pub(crate) type Block = [u8; BLOCK];
pub(crate) type Uuid = [u8; 16];

const STORE_MAGIC: &[u8; 8] = b"PBSS3ST1";
const SEGMENT_MAGIC: &[u8; 8] = b"PBSS3SG1";
const FOOTER_MAGIC: &[u8; 8] = b"PBSS3FT1";
const TRAILER_MAGIC: &[u8; 8] = b"PBSS3TR1";
const VERSION: u32 = 1;
const KIND_NORMAL: u32 = 1;
const KIND_COMPACTED: u32 = 2;
const RECORD_VERSION: u8 = 1;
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
        let id = crc32c::crc32c(&segment.to_le_bytes());
        Self(crc32c::crc32c_append(id, uuid))
    }
}

/// Takes fields off the front of a byte slice.
pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }
}

/// Builds a block: magic, checksum of the rest, version, fields, zeros.
fn seal_block(magic: [u8; 8], seed: Seed, fields: &[&[u8]]) -> Block {
    let mut rest = VERSION.to_le_bytes().to_vec();
    rest.extend(fields.concat());
    rest.resize(BLOCK - 12, 0);
    let crc = crc32c::crc32c_append(seed.0, &rest).to_le_bytes();
    let mut block = [0; BLOCK];
    let bytes = magic.into_iter().chain(crc).chain(rest);
    for (to, from) in block.iter_mut().zip(bytes) {
        *to = from;
    }
    block
}

/// Checks a block from [`seal_block`] and returns its version and a reader for its fields.
fn open_any_version(block: &Block, magic: [u8; 8], seed: Seed) -> Option<(u32, Reader<'_>)> {
    let mut r = Reader(block);
    let magic_ok = r.array()? == magic;
    let crc_ok = r.u32()? == crc32c::crc32c_append(seed.0, r.0);
    let version = r.u32()?;
    (magic_ok && crc_ok).then_some((version, r))
}

/// Like [`open_any_version`], for blocks of the version that this program writes.
fn open_block(block: &Block, magic: [u8; 8], seed: Seed) -> Option<Reader<'_>> {
    let (version, r) = open_any_version(block, magic, seed)?;
    (version == VERSION).then_some(r)
}

impl Record {
    /// Offset of the payload in the segment.
    pub(crate) fn payload_offset(&self) -> u64 {
        let lens = [
            RECORD_HEADER,
            self.key.bucket().len(),
            1,
            self.key.key().len(),
        ];
        let head: usize = lens.iter().sum();
        u64::from(self.offset).saturating_add(head.try_into().unwrap_or(u64::MAX))
    }

    /// First byte after the payload.
    pub(crate) fn end(&self) -> u64 {
        self.payload_offset()
            .saturating_add(self.payload_len.into())
    }

    /// Header and key, to be followed by the payload.
    pub(crate) fn encode_head(&self, seed: Seed, batch: u32) -> Vec<u8> {
        let key = self.key.to_stored();
        // `ObjectKey` limits keys to far less than this.
        let key_len = u16::try_from(key.len()).unwrap_or(u16::MAX);
        let mut out = Vec::with_capacity(RECORD_HEADER.saturating_add(key.len()));
        out.extend(RECORD_MAGIC);
        out.extend([RECORD_VERSION, 0]);
        out.extend(key_len.to_le_bytes());
        for field in [
            self.payload_len,
            batch,
            self.mtime,
            self.offset,
            self.payload_crc,
        ] {
            out.extend(field.to_le_bytes());
        }
        let crc = crc32c::crc32c_append(seed.0, &out);
        out.extend(crc32c::crc32c_append(crc, &key).to_le_bytes());
        out.extend(key);
        out
    }

    /// Reads header and key from the start of `buf`, which was read at `offset`. Also returns the
    /// batch number.
    pub(crate) fn decode_head(buf: &[u8], seed: Seed, offset: u64) -> Option<(Self, u32)> {
        let mut r = Reader(buf);
        let checked = buf.get(..RECORD_HEADER - 4)?;
        if r.array()? != RECORD_MAGIC || r.array()? != [RECORD_VERSION, 0] {
            return None;
        }
        let key_len = usize::from(r.u16()?);
        let (payload_len, batch, mtime) = (r.u32()?, r.u32()?, r.u32()?);
        let (own_offset, payload_crc, crc) = (r.u32()?, r.u32()?, r.u32()?);
        let key = r.take(key_len)?;
        let actual = crc32c::crc32c_append(crc32c::crc32c_append(seed.0, checked), key);
        if crc != actual || u64::from(own_offset) != offset || payload_len > MAX_PAYLOAD {
            return None;
        }
        let record = Self {
            key: ObjectKey::from_stored(key)?,
            offset: own_offset,
            payload_len,
            mtime,
            payload_crc,
        };
        Some((record, batch))
    }
}

impl StoreId {
    pub(crate) fn encode(&self) -> Block {
        let fields = [&self.uuid[..], &self.created.to_le_bytes()];
        seal_block(*STORE_MAGIC, Seed(0), &fields)
    }

    pub(crate) fn decode(block: &Block) -> Option<Self> {
        let mut r = open_block(block, *STORE_MAGIC, Seed(0))?;
        Some(Self {
            uuid: r.array()?,
            created: r.u64()?,
        })
    }

    /// Whether this is an intact `STORE` file of a later version. Every change to any of the
    /// formats has to raise the version in this file, because it is the first one that is read.
    pub(crate) fn is_newer(block: &Block) -> bool {
        open_any_version(block, *STORE_MAGIC, Seed(0)).is_some_and(|(found, _)| found > VERSION)
    }
}

impl SegmentHeader {
    pub(crate) fn seed(&self) -> Seed {
        Seed::new(&self.uuid, self.id)
    }

    /// Uses at most [`MAX_SOURCES`] sources.
    pub(crate) fn encode(&self) -> Block {
        let (kind, sources) = match &self.kind {
            Kind::Normal => (KIND_NORMAL, &[][..]),
            Kind::Compacted { sources } => (KIND_COMPACTED, sources.as_slice()),
        };
        let count = u32::try_from(sources.len()).unwrap_or(u32::MAX);
        let sources: Vec<u8> = sources.iter().flat_map(|id| id.to_le_bytes()).collect();
        let fields = [
            &self.id.to_le_bytes()[..],
            &self.uuid,
            &self.created.to_le_bytes(),
            &kind.to_le_bytes(),
            &count.to_le_bytes(),
            &sources,
        ];
        seal_block(*SEGMENT_MAGIC, Seed(0), &fields)
    }

    pub(crate) fn decode(block: &Block) -> Option<Self> {
        let mut r = open_block(block, *SEGMENT_MAGIC, Seed(0))?;
        let (id, uuid, created) = (r.u64()?, r.array()?, r.u64()?);
        let (kind, count) = (r.u32()?, usize::try_from(r.u32()?).ok()?);
        let kind = match kind {
            KIND_NORMAL => Kind::Normal,
            KIND_COMPACTED if count <= MAX_SOURCES => Kind::Compacted {
                sources: (0..count).map(|_| r.u64()).collect::<Option<_>>()?,
            },
            _ => return None,
        };
        Some(Self {
            id,
            uuid,
            kind,
            created,
        })
    }
}

impl Trailer {
    pub(crate) fn encode(&self, seed: Seed) -> Block {
        let fields = [
            &self.footer_offset.to_le_bytes()[..],
            &self.footer_len.to_le_bytes(),
            &self.entries.to_le_bytes(),
            &self.last_batch.to_le_bytes(),
        ];
        seal_block(*TRAILER_MAGIC, seed, &fields)
    }

    pub(crate) fn decode(block: &Block, seed: Seed) -> Option<Self> {
        let mut r = open_block(block, *TRAILER_MAGIC, seed)?;
        Some(Self {
            footer_offset: r.u64()?,
            footer_len: r.u64()?,
            entries: r.u32()?,
            last_batch: r.u32()?,
        })
    }
}

/// Magic, entry count, entries, checksum.
pub(crate) fn encode_footer(records: &[Record], seed: Seed) -> Vec<u8> {
    let mut out = FOOTER_MAGIC.to_vec();
    out.extend(
        u32::try_from(records.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    for record in records {
        for field in [
            record.offset,
            record.payload_len,
            record.mtime,
            record.payload_crc,
        ] {
            out.extend(field.to_le_bytes());
        }
        let key = record.key.to_stored();
        out.extend(u16::try_from(key.len()).unwrap_or(u16::MAX).to_le_bytes());
        out.extend(key);
    }
    let crc = crc32c::crc32c_append(seed.0, &out);
    out.extend(crc.to_le_bytes());
    out
}

pub(crate) fn decode_footer(bytes: &[u8], seed: Seed) -> Option<Vec<Record>> {
    let (body, crc) = bytes.split_last_chunk::<4>()?;
    if u32::from_le_bytes(*crc) != crc32c::crc32c_append(seed.0, body) {
        return None;
    }
    let mut r = Reader(body);
    if r.array()? != *FOOTER_MAGIC {
        return None;
    }
    let count = r.u32()?;
    let mut records = Vec::new();
    for _ in 0..count {
        let (offset, payload_len, mtime, payload_crc) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        let key_len = r.u16()?.into();
        records.push(Record {
            key: ObjectKey::from_stored(r.take(key_len)?)?,
            offset,
            payload_len,
            mtime,
            payload_crc,
        });
    }
    r.0.is_empty().then_some(records)
}

/// Rounds up to a multiple of `unit`.
pub(crate) fn align(offset: u64, unit: u64) -> u64 {
    offset.checked_next_multiple_of(unit).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "format_tests.rs"]
pub(crate) mod tests;
