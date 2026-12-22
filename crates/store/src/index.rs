//! The in-memory map from keys to positions. Listing never touches the disk.

use crate::key::{Digest, ObjectKey, chunk_key, hex, nibble};
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::iter::Peekable;
use std::ops::Bound;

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

/// What a bucket holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketUsage {
    /// Its name.
    pub name: String,
    /// Number of objects, chunks included.
    pub objects: u64,
    /// Their size.
    pub bytes: u64,
    /// Chunks by datastore.
    pub datastores: Vec<DatastoreUsage>,
}

/// The chunks of a datastore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatastoreUsage {
    /// Its name.
    pub name: String,
    /// Number of chunks.
    pub chunks: u64,
    /// Their size.
    pub bytes: u64,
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

/// The entity tag an object with this key and content gets.
pub(crate) fn etag(key: &ObjectKey, len: u32, payload_crc: u32) -> String {
    key.chunk_ref().map_or_else(
        || keyed_etag(len, payload_crc),
        |(_, digest)| chunk_etag(&digest),
    )
}

fn chunk_etag(digest: &Digest) -> String {
    hex(digest.get(..16).unwrap_or_default())
}

fn keyed_etag(len: u32, payload_crc: u32) -> String {
    format!("{payload_crc:08x}-{len:x}")
}

fn entry(key: String, loc: Loc, etag: String) -> ListEntry {
    ListEntry {
        key,
        size: loc.len,
        mtime: loc.mtime,
        etag,
    }
}

type Source<'a> = Peekable<Box<dyn Iterator<Item = ListEntry> + 'a>>;

fn source<'a>(entries: impl Iterator<Item = ListEntry> + 'a) -> Source<'a> {
    let entries: Box<dyn Iterator<Item = ListEntry> + 'a> = Box::new(entries);
    entries.peekable()
}

/// Where listing starts among the chunks of one datastore, if any of their keys can be in range.
fn first_digest(space: &str, start: Bound<&str>) -> Option<Bound<Digest>> {
    let (Bound::Included(text) | Bound::Excluded(text)) = start else {
        return Some(Bound::Unbounded);
    };
    let base = format!("{space}/.chunks/");
    let Some(rest) = text.strip_prefix(&base) else {
        return (text < base.as_str()).then_some(Bound::Unbounded);
    };
    // Follow `rest` along the form `hhhh/hhhh…` for as long as it can be part of a chunk key.
    let mut digits: Vec<u8> = Vec::with_capacity(64);
    let digest = |digits: &[u8], fill: u8| {
        let mut digest = Digest::default();
        for (i, byte) in digest.iter_mut().enumerate() {
            let digit = |n: usize| digits.get(n).copied().unwrap_or(fill);
            let high = i.saturating_mul(2);
            *byte = digit(high) << 4 | digit(high.saturating_add(1));
        }
        digest
    };
    for (i, found) in rest.bytes().enumerate() {
        let expected = match i {
            4 => Some(b'/'),
            5..=8 => rest.as_bytes().get(i.saturating_sub(5)).copied(),
            69.. => return Some(Bound::Excluded(digest(&digits, 0))),
            _ => None,
        };
        if let Some(expected) = expected {
            match found.cmp(&expected) {
                Ordering::Less => return Some(Bound::Included(digest(&digits, 0))),
                Ordering::Greater => return Some(Bound::Excluded(digest(&digits, 0xf))),
                Ordering::Equal => {}
            }
        } else if let Some(digit) = nibble(found) {
            digits.push(digit);
        } else if found > b'f' {
            return Some(Bound::Excluded(digest(&digits, 0xf)));
        } else {
            // Between the digits and the letters, or before both.
            if found > b'9' {
                digits.push(0xa);
            }
            return Some(Bound::Included(digest(&digits, 0)));
        }
    }
    let whole = digest(&digits, 0);
    let is_whole_key = rest.len() == 69;
    Some(match start {
        Bound::Excluded(_) if is_whole_key => Bound::Excluded(whole),
        _ => Bound::Included(whole),
    })
}

impl Index {
    pub(crate) fn get(&self, key: &ObjectKey) -> Option<Indexed> {
        let buckets = self.buckets.read();
        let bucket = buckets.get(key.bucket())?;
        if let Some((prefix, digest)) = key.chunk_ref() {
            let loc = *bucket.spaces.get(prefix)?.get(&digest)?;
            let etag = chunk_etag(&digest);
            return Some(Indexed { loc, etag });
        }
        let (loc, crc) = *bucket.keyed.get(key.key())?;
        let etag = keyed_etag(loc.len, crc);
        Some(Indexed { loc, etag })
    }

    /// Returns the position this one replaces.
    pub(crate) fn insert(&self, key: &ObjectKey, loc: Loc, payload_crc: u32) -> Option<Loc> {
        let mut buckets = self.buckets.write();
        let bucket = buckets.entry(key.bucket().into()).or_default();
        if let Some((prefix, digest)) = key.chunk_ref() {
            let space = bucket.spaces.entry(prefix.into()).or_default();
            return space.insert(digest, loc);
        }
        let old = bucket.keyed.insert(key.key().into(), (loc, payload_crc));
        old.map(|(loc, _)| loc)
    }

    pub(crate) fn remove(&self, key: &ObjectKey) -> Option<Loc> {
        let mut buckets = self.buckets.write();
        let bucket = buckets.get_mut(key.bucket())?;
        if let Some((prefix, digest)) = key.chunk_ref() {
            return bucket.spaces.get_mut(prefix)?.remove(&digest);
        }
        bucket.keyed.remove(key.key()).map(|(loc, _)| loc)
    }

    /// Up to `max` objects whose keys start with `prefix` and come after `after`.
    pub(crate) fn list(&self, bucket: &str, prefix: &str, after: &str, max: usize) -> ListPage {
        let buckets = self.buckets.read();
        let Some(bucket) = buckets.get(bucket) else {
            return ListPage::default();
        };
        let start = if after >= prefix && !after.is_empty() {
            Bound::Excluded(after)
        } else {
            Bound::Included(prefix)
        };
        let keyed = bucket.keyed.range::<str, _>((start, Bound::Unbounded));
        let keyed =
            keyed.map(|(key, (loc, crc))| entry(key.to_string(), *loc, keyed_etag(loc.len, *crc)));
        let mut sources = vec![source(keyed)];
        for (space, chunks) in &bucket.spaces {
            if let Some(first) = first_digest(space, start) {
                let chunks = chunks.range((first, Bound::Unbounded));
                let chunks = chunks.map(move |(digest, loc)| {
                    entry(chunk_key(space, digest), *loc, chunk_etag(digest))
                });
                sources.push(source(chunks));
            }
        }
        // Every source is sorted, and there are few of them: always take the smallest next key.
        let mut merged = std::iter::from_fn(|| {
            let next_key = |source: &mut Source<'_>| source.peek().map(|e| e.key.clone());
            let (_, source) = sources
                .iter_mut()
                .filter_map(|source| Some((next_key(source)?, source)))
                .min_by(|a, b| a.0.cmp(&b.0))?;
            source.next().filter(|entry| entry.key.starts_with(prefix))
        });
        let entries: Vec<_> = merged.by_ref().take(max).collect();
        let truncated = max > 0 && merged.next().is_some();
        ListPage { entries, truncated }
    }

    /// What each bucket holds.
    // ponytail: counts everything each time, some ms for a million chunks. Keep running totals
    // if somebody needs this more often than a web page does.
    pub(crate) fn usage(&self) -> Vec<BucketUsage> {
        let bytes = |total: u64, loc: &Loc| total.saturating_add(loc.len.into());
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        let buckets = self.buckets.read();
        let usage = buckets.iter().map(|(name, bucket)| {
            let spaces = bucket
                .spaces
                .iter()
                .filter(|(_, chunks)| !chunks.is_empty());
            let datastores: Vec<_> = spaces
                .map(|(name, chunks)| DatastoreUsage {
                    name: name.to_string(),
                    chunks: count(chunks.len()),
                    bytes: chunks.values().fold(0, bytes),
                })
                .collect();
            let keyed = bucket.keyed.values().map(|(loc, _)| loc).fold(0, bytes);
            let add = |total: u64, more: u64| total.saturating_add(more);
            BucketUsage {
                name: name.to_string(),
                objects: datastores
                    .iter()
                    .map(|d| d.chunks)
                    .fold(count(bucket.keyed.len()), add),
                bytes: datastores.iter().map(|d| d.bytes).fold(keyed, add),
                datastores,
            }
        });
        usage.filter(|bucket| bucket.objects > 0).collect()
    }

    /// Number of live objects.
    pub(crate) fn len(&self) -> usize {
        let buckets = self.buckets.read();
        let count = |b: &Bucket| b.spaces.values().map(BTreeMap::len).sum::<usize>();
        buckets
            .values()
            .map(|b| count(b).saturating_add(b.keyed.len()))
            .sum()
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
    fn usage_counts_each_bucket_and_datastore() {
        let index = Index::default();
        let add = |bucket: &str, key: &str, len| {
            let key = ObjectKey::new(bucket, key).unwrap();
            index.insert(&key, Loc { len, ..loc(1) }, 0);
        };
        let chunk = |space: &str, n: u8| {
            let digest = format!("{n:02x}").repeat(32);
            format!("{space}/.chunks/{}/{digest}", &digest[..4])
        };
        add("a", &chunk("x", 1), 10);
        add("a", &chunk("x", 2), 20);
        add("a", &chunk("y", 1), 5);
        add("a", "x/vm/1", 3);
        add("b", "file", 7);
        let usage = index.usage();
        assert_eq!(usage.len(), 2);
        assert_eq!((usage[0].objects, usage[0].bytes), (4, 38));
        let of = |n: usize| {
            let space = &usage[0].datastores[n];
            (space.name.as_str(), space.chunks, space.bytes)
        };
        assert_eq!((of(0), of(1)), (("x", 2, 30), ("y", 1, 5)));
        assert_eq!((usage[1].name.as_str(), usage[1].bytes), ("b", 7));
        // An emptied bucket is no longer listed.
        index.remove(&ObjectKey::new("b", "file").unwrap());
        assert_eq!(index.usage().len(), 1);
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
