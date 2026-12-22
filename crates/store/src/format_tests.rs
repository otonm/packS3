use super::*;
use proptest::prelude::*;
use std::path::Path;

pub(crate) const UUID: Uuid = *b"0123456789abcdef";

pub(crate) fn seed() -> Seed {
    Seed::new(&UUID, 7)
}

pub(crate) fn header(kind: Kind) -> SegmentHeader {
    SegmentHeader {
        id: 7,
        uuid: UUID,
        kind,
        created: 1_800_000_000,
    }
}

pub(crate) fn record(key: &str, offset: u32, payload: &[u8]) -> Record {
    Record {
        key: ObjectKey::new("pbs", key).unwrap(),
        offset,
        payload_len: payload.len().try_into().unwrap(),
        mtime: 1_800_000_001,
        payload_crc: crc32c::crc32c(payload),
    }
}

fn trailer() -> Trailer {
    Trailer {
        footer_offset: 8192,
        footer_len: 100,
        entries: 2,
        last_batch: 3,
    }
}

/// Compares with a stored file. A difference means a new format version.
/// Run with `UPDATE_GOLDEN=1` to create the files.
pub(crate) fn golden(name: &str, bytes: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, bytes).unwrap();
    }
    assert!(std::fs::read(&path).unwrap() == bytes, "{name} changed");
}

#[test]
fn golden_files() {
    golden(
        "store.bin",
        &StoreId {
            uuid: UUID,
            created: 5,
        }
        .encode(),
    );
    golden("segment_header.bin", &header(Kind::Normal).encode());
    let compacted = Kind::Compacted {
        sources: vec![3, 5],
    };
    golden("segment_header_compacted.bin", &header(compacted).encode());
    golden(
        "record_head.bin",
        &record("ds/x", 4096, b"hello").encode_head(seed(), 2),
    );
    let records = [record("ds/x", 4096, b"hello"), record("ds/y", 4144, b"")];
    golden("footer.bin", &encode_footer(&records, seed()));
    golden("trailer.bin", &trailer().encode(seed()));
}

#[test]
fn record_layout_matches_the_design() {
    let head = record("k", 4096, b"hello").encode_head(seed(), 2);
    assert_eq!(head.len(), 32 + 5);
    assert_eq!(head[..4], RECORD_MAGIC);
    assert_eq!(head[4..8], [1, 0, 5, 0]);
    assert_eq!(head[8..16], [5, 0, 0, 0, 2, 0, 0, 0]);
    assert_eq!(head[20..24], 4096_u32.to_le_bytes());
    assert_eq!(head[24..28], crc32c::crc32c(b"hello").to_le_bytes());
    assert_eq!(&head[32..], b"pbs\0k");
}

#[test]
fn blocks_round_trip() {
    let id = StoreId {
        uuid: UUID,
        created: 5,
    };
    assert_eq!(StoreId::decode(&id.encode()), Some(id));
    let most = (1..=254).collect();
    for kind in [
        Kind::Normal,
        Kind::Compacted { sources: vec![1] },
        Kind::Compacted { sources: most },
    ] {
        let h = header(kind);
        assert_eq!(SegmentHeader::decode(&h.encode()), Some(h));
    }
    assert_eq!(
        Trailer::decode(&trailer().encode(seed()), seed()),
        Some(trailer())
    );
    assert_eq!(
        Trailer::decode(&trailer().encode(seed()), Seed::new(&UUID, 8)),
        None
    );
}

/// Every single flipped bit must make `ok` false.
pub(crate) fn assert_every_bit_matters(bytes: &[u8], ok: impl Fn(&[u8]) -> bool) {
    assert!(ok(bytes));
    let mut copy = bytes.to_vec();
    for bit in 0..bytes.len() * 8 {
        copy[bit / 8] ^= 1 << (bit % 8);
        assert!(!ok(&copy), "bit {bit}");
        copy[bit / 8] ^= 1 << (bit % 8);
    }
}

#[test]
fn any_flipped_bit_is_detected() {
    let block = |b: &[u8]| Block::try_from(b).unwrap();
    let id = StoreId {
        uuid: UUID,
        created: 5,
    };
    assert_every_bit_matters(&id.encode(), |b| StoreId::decode(&block(b)).is_some());
    let h = header(Kind::Compacted {
        sources: vec![3, 5],
    });
    assert_every_bit_matters(&h.encode(), |b| SegmentHeader::decode(&block(b)).is_some());
    assert_every_bit_matters(&trailer().encode(seed()), |b| {
        Trailer::decode(&block(b), seed()).is_some()
    });
    let head = record("ds/x", 4096, b"hello").encode_head(seed(), 2);
    assert_every_bit_matters(&head, |b| Record::decode_head(b, seed(), 4096).is_some());
    let footer = encode_footer(&[record("ds/x", 4096, b"hello")], seed());
    assert_every_bit_matters(&footer, |b| decode_footer(b, seed()).is_some());
}

#[test]
fn record_is_only_valid_in_its_own_place() {
    let head = record("ds/x", 4096, b"hello").encode_head(seed(), 2);
    assert!(Record::decode_head(&head, seed(), 4096).is_some());
    assert!(Record::decode_head(&head, seed(), 8192).is_none());
    assert!(Record::decode_head(&head, Seed::new(&UUID, 8), 4096).is_none());
    assert!(Record::decode_head(&head, Seed::new(b"another store id", 7), 4096).is_none());
    assert!(Record::decode_head(&head[..head.len() - 1], seed(), 4096).is_none());
}

#[test]
fn limits_are_enforced_when_decoding() {
    let mut r = record("ds/x", 4096, b"");
    r.payload_len = MAX_PAYLOAD;
    assert!(Record::decode_head(&r.encode_head(seed(), 1), seed(), 4096).is_some());
    r.payload_len += 1;
    assert!(Record::decode_head(&r.encode_head(seed(), 1), seed(), 4096).is_none());
    let too_many = header(Kind::Compacted {
        sources: (1..=255).collect(),
    });
    assert_eq!(SegmentHeader::decode(&too_many.encode()), None);
}

#[test]
fn aligns_up() {
    assert_eq!([0, 1, 8, 9].map(|n| align(n, 8)), [0, 8, 8, 16]);
}

proptest! {
    #[test]
    fn records_round_trip(key in "[a-zA-Z0-9/.:é]{1,80}", offset: u32, payload: Vec<u8>, batch: u32) {
        let r = record(&key, offset, &payload);
        let mut bytes = r.encode_head(seed(), batch);
        prop_assert_eq!(r.payload_offset(), u64::from(offset) + bytes.len() as u64);
        prop_assert_eq!(r.end(), r.payload_offset() + payload.len() as u64);
        bytes.extend(&payload);
        prop_assert_eq!(Record::decode_head(&bytes, seed(), offset.into()), Some((r, batch)));
    }

    #[test]
    fn footers_round_trip(keys in proptest::collection::vec("[a-z/]{1,20}", 0..50)) {
        let records: Vec<_> = keys.iter().zip(0..).map(|(k, i)| record(k, i * 64, k.as_bytes())).collect();
        prop_assert_eq!(decode_footer(&encode_footer(&records, seed()), seed()), Some(records));
    }

    #[test]
    fn decoders_never_panic(bytes: Vec<u8>) {
        let _ = Record::decode_head(&bytes, seed(), 0);
        let _ = decode_footer(&bytes, seed());
    }
}
