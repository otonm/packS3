//! The in-memory map from keys to positions. Listing never touches the disk.

use crate::key::{Digest, ObjectKey, chunk_key, hex, split_chunk};
use parking_lot::RwLock;
use std::collections::BTreeMap;

/// Where a record is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loc {
    pub(crate) segment: u32,
    /// Offset of the record header.
    pub(crate) offset: u32,
    /// Payload length.
    pub(crate) len: u32,
    pub(crate) mtime: u32,
}

/// An indexed object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Indexed {
    pub(crate) loc: Loc,
    pub(crate) etag: String,
}

/// One object in a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    /// The key inside the bucket.
    pub key: String,
    /// Size in bytes.
    pub size: u32,
    /// Modification time, Unix seconds.
    pub mtime: u32,
    /// Entity tag, without quotes.
    pub etag: String,
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListPage {
    /// In byte order of their keys.
    pub entries: Vec<ListEntry>,
    /// Whether there are more after the last one.
    pub truncated: bool,
}

/// All live objects.
#[derive(Debug, Default)]
pub(crate) struct Index {
    buckets: RwLock<BTreeMap<Box<str>, Bucket>>,
}

#[derive(Debug, Default)]
struct Bucket {
    /// Chunks by datastore prefix.
    spaces: BTreeMap<Box<str>, BTreeMap<Digest, Loc>>,
    /// Everything else, with payload checksums.
    keyed: BTreeMap<Box<str>, (Loc, u32)>,
}

impl Index {
    pub(crate) fn get(&self, key: &ObjectKey) -> Option<Indexed> {
        unimplemented!()
    }

    /// Returns the position this one replaces.
    pub(crate) fn insert(&self, key: &ObjectKey, loc: Loc, payload_crc: u32) -> Option<Loc> {
        unimplemented!()
    }

    pub(crate) fn remove(&self, key: &ObjectKey) -> Option<Loc> {
        unimplemented!()
    }

    /// Up to `max` objects whose keys start with `prefix` and come after `after`.
    pub(crate) fn list(&self, bucket: &str, prefix: &str, after: &str, max: usize) -> ListPage {
        unimplemented!()
    }

    /// Number of live objects.
    pub(crate) fn len(&self) -> usize {
        unimplemented!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn loc(n: u32) -> Loc {
        Loc {
            segment: 1,
            offset: n,
            len: n,
            mtime: 9,
        }
    }

    fn put(index: &Index, key: &str) {
        index.insert(&ObjectKey::new("b", key).unwrap(), loc(3), 0xab);
    }

    fn digest(first: u8, last: u8) -> Digest {
        let mut d = [0x55; 32];
        d[0] = first;
        d[31] = last;
        d
    }

    fn all_pages(index: &Index, prefix: &str, page: usize) -> Vec<String> {
        let mut keys = Vec::new();
        let mut after = String::new();
        loop {
            let found = index.list("b", prefix, &after, page);
            assert!(found.entries.len() <= page);
            keys.extend(found.entries.into_iter().map(|e| e.key));
            if !found.truncated {
                return keys;
            }
            after.clone_from(keys.last().unwrap());
        }
    }

    #[test]
    fn insert_get_remove() {
        let index = Index::default();
        let chunk = ObjectKey::new("b", &chunk_key("ds", &digest(0xab, 1))).unwrap();
        let blob = ObjectKey::new("b", "ds/.in-use").unwrap();
        assert_eq!(index.insert(&chunk, loc(1), 5), None);
        assert_eq!(index.insert(&blob, loc(2), 0xbeef), None);
        assert_eq!(
            index.get(&chunk).unwrap().etag,
            "ab555555555555555555555555555555"
        );
        assert_eq!(
            index.get(&blob),
            Some(Indexed {
                loc: loc(2),
                etag: "0000beef-2".into()
            })
        );
        assert_eq!(index.insert(&blob, loc(3), 0), Some(loc(2)));
        assert_eq!(index.len(), 2);
        assert_eq!(index.remove(&blob), Some(loc(3)));
        assert_eq!(index.remove(&blob), None);
        assert_eq!(index.get(&ObjectKey::new("c", "ds/.in-use").unwrap()), None);
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn listing_order_matches_full_key_order() {
        let index = Index::default();
        let bad = format!("{}.0.bad", chunk_key("a", &digest(1, 1)));
        let mut keys = vec![
            chunk_key("a", &digest(1, 1)),
            chunk_key("a", &digest(1, 2)),
            chunk_key("a-b", &digest(1, 1)),
            chunk_key("a/.chunks/0155", &digest(1, 1)),
            bad,
            "a".into(),
            "a/.cnt/x".into(),
            "a/.in-use".into(),
            "é".into(),
        ];
        for key in &keys {
            put(&index, key);
        }
        put(&index, "zz");
        index.remove(&ObjectKey::new("b", "zz").unwrap());
        keys.sort();
        for page in 1..=10 {
            assert_eq!(all_pages(&index, "", page), keys);
        }
        let under_a: Vec<_> = keys
            .iter()
            .filter(|k| k.starts_with("a/"))
            .cloned()
            .collect();
        assert_eq!(all_pages(&index, "a/", 2), under_a);
        assert_eq!(index.list("none", "", "", 10), ListPage::default());
        assert_eq!(index.list("b", "", "", 0).entries, []);
    }

    #[test]
    fn token_survives_deleted_key() {
        let index = Index::default();
        let keys: Vec<_> = (0..9).map(|i| chunk_key("ds", &digest(i, 0))).collect();
        for key in &keys {
            put(&index, key);
        }
        let first = index.list("b", "ds/", "", 4);
        assert!(first.truncated);
        for entry in &first.entries {
            index.remove(&ObjectKey::new("b", &entry.key).unwrap());
        }
        let rest = index.list("b", "ds/", &first.entries[3].key, 100);
        let rest: Vec<_> = rest.entries.into_iter().map(|e| e.key).collect();
        assert_eq!(rest, keys[4..]);
    }

    #[test]
    fn uses_at_most_100_bytes_per_chunk() {
        const CHUNKS: u32 = 1_000_000;
        let resident = || {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            statm.split(' ').nth(1).unwrap().parse::<u64>().unwrap() * 4096
        };
        let index = Index::default();
        let before = resident();
        let mut buckets = index.buckets.write();
        let space = buckets
            .entry("b".into())
            .or_default()
            .spaces
            .entry("ds".into())
            .or_default();
        for i in 0..CHUNKS {
            // Not a hash, but in random order like one.
            let mut d = [0; 32];
            d[..4].copy_from_slice(&i.wrapping_mul(0x9E37_79B1).to_be_bytes());
            space.insert(d, loc(i));
        }
        let per_chunk = (resident() - before) / u64::from(CHUNKS);
        assert!(per_chunk <= 100, "{per_chunk} bytes per chunk");
    }

    proptest! {
        #[test]
        fn listing_matches_a_simple_model(
            chunks in proptest::collection::btree_set(("(a|a-b|a/c)", 0..3_u8, 0..3_u8), 0..20),
            others in proptest::collection::btree_set("a(/\\.chunks/(0|05|0155/0|~)|-b|/c)?[-/0:~]?", 0..10),
            prefix in "(a|a/|a-|a/\\.chunks/0[01]?|)",
            after in "(|a|a/\\.chunks/|a/\\.chunks/(:|0|00|01|0155|0155:|0155/|0155/0|0155/1|0155/0155:|0155/~|g|~))",
            page in 1..5_usize,
        ) {
            let index = Index::default();
            let mut keys: Vec<String> = chunks.iter().map(|(p, a, b)| chunk_key(p, &digest(*a, *b))).collect();
            keys.extend(others);
            for key in &keys {
                put(&index, key);
            }
            keys.sort();
            let expected: Vec<_> = keys.iter().filter(|k| k.starts_with(&prefix)).cloned().collect();
            prop_assert_eq!(&all_pages(&index, &prefix, page), &expected);
            let later: Vec<_> = expected.into_iter().filter(|k| **k > *after).collect();
            let found = index.list("b", &prefix, &after, 1000).entries;
            prop_assert_eq!(found.into_iter().map(|e| e.key).collect::<Vec<_>>(), later);
        }
    }
}
