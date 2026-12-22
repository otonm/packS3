//! Object keys, and recognising PBS chunks among them.

use std::fmt::{self, Write};

/// Longest key S3 allows, in bytes.
pub const MAX_KEY_LEN: usize = 1024;

/// Longest bucket name S3 allows, in bytes.
pub(crate) const MAX_BUCKET_LEN: usize = 63;

/// SHA-256 digest that names a chunk.
pub(crate) type Digest = [u8; 32];

/// A bucket and a key inside it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectKey {
    bucket: Box<str>,
    key: Box<str>,
}

/// Why a key was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidKey;

impl fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "key must be 1 to {MAX_KEY_LEN} bytes without NUL")
    }
}

impl std::error::Error for InvalidKey {}

impl ObjectKey {
    /// Checks and builds a key.
    ///
    /// # Errors
    /// If a part is empty, too long or contains NUL.
    pub fn new(bucket: &str, key: &str) -> Result<Self, InvalidKey> {
        let ok = |part: &str, max| !part.is_empty() && part.len() <= max && !part.contains('\0');
        if !ok(bucket, MAX_BUCKET_LEN) || !ok(key, MAX_KEY_LEN) {
            return Err(InvalidKey);
        }
        Ok(Self {
            bucket: bucket.into(),
            key: key.into(),
        })
    }

    /// The bucket name.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The key inside the bucket.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The datastore prefix and digest, if this key names a chunk.
    #[must_use]
    pub fn chunk_ref(&self) -> Option<(&str, Digest)> {
        split_chunk(&self.key)
    }

    /// The form stored in records: bucket, NUL, key.
    pub(crate) fn to_stored(&self) -> Vec<u8> {
        [self.bucket.as_bytes(), b"\0", self.key.as_bytes()].concat()
    }

    pub(crate) fn from_stored(stored: &[u8]) -> Option<Self> {
        let (bucket, key) = std::str::from_utf8(stored).ok()?.split_once('\0')?;
        Self::new(bucket, key).ok()
    }
}

/// Splits `<prefix>/.chunks/<4 hex>/<64 hex>`. Anything else is not a chunk.
pub(crate) fn split_chunk(key: &str) -> Option<(&str, Digest)> {
    let (head, name) = key.rsplit_once('/')?;
    let (head, group) = head.rsplit_once('/')?;
    let prefix = head.strip_suffix("/.chunks")?;
    if prefix.is_empty() || name.len() != 64 || group.len() != 4 || !name.starts_with(group) {
        return None;
    }
    let mut digest = Digest::default();
    let (pairs, _) = name.as_bytes().as_chunks::<2>();
    for (byte, [high, low]) in digest.iter_mut().zip(pairs) {
        *byte = nibble(*high)? << 4 | nibble(*low)?;
    }
    Some((prefix, digest))
}

/// The key of a chunk; the opposite of [`split_chunk`].
pub(crate) fn chunk_key(prefix: &str, digest: &Digest) -> String {
    let name = hex(digest);
    let group = name.get(..4).unwrap_or_default();
    format!("{prefix}/.chunks/{group}/{name}")
}

/// Value of a lowercase hex digit.
pub(crate) fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => digit.checked_sub(b'0'),
        b'a'..=b'f' => digit.checked_sub(b'a' - 10),
        _ => None,
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        // Writing to a string cannot fail.
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "00ff89abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123";

    #[test]
    fn recognises_chunks() {
        let key = format!("ds/.chunks/00ff/{HEX}");
        let (prefix, digest) = split_chunk(&key).unwrap();
        assert_eq!(prefix, "ds");
        assert_eq!(digest[..3], [0x00, 0xff, 0x89]);
        assert_eq!(chunk_key(prefix, &digest), key);
        assert_eq!(
            split_chunk(&format!("a/b/.chunks/00ff/{HEX}")).unwrap().0,
            "a/b"
        );
    }

    #[test]
    fn everything_else_is_not_a_chunk() {
        for key in [
            format!("ds/.chunks/00ff/{HEX}.0.bad"),
            format!("ds/.chunks/00fe/{HEX}"),
            format!("ds/.chunks/00ff/{}", HEX.to_uppercase()),
            format!("ds/.chunks/00ff/{}", &HEX[1..]),
            format!("ds/.chunk/00ff/{HEX}"),
            format!("/.chunks/00ff/{HEX}"),
            format!(".chunks/00ff/{HEX}"),
            "ds/.cnt/vm/100/2026-12-22T10:00:00Z/index.json.blob".into(),
            "ds/.chunks/00ff/é".into(),
            String::new(),
        ] {
            assert_eq!(split_chunk(&key), None, "{key}");
        }
    }

    #[test]
    fn keys_are_checked() {
        assert!(ObjectKey::new("b", "k").is_ok());
        assert!(ObjectKey::new("b", &"k".repeat(1024)).is_ok());
        for (bucket, key) in [
            ("", "k"),
            ("b", ""),
            ("b", "a\0b"),
            ("a\0b", "k"),
            ("b", &"k".repeat(1025)),
            (&"b".repeat(64), "k"),
        ] {
            assert_eq!(ObjectKey::new(bucket, key), Err(InvalidKey));
        }
    }

    #[test]
    fn stored_form_round_trips() {
        let key = ObjectKey::new("pbs", "ds/ä b").unwrap();
        assert_eq!(key.to_stored(), "pbs\0ds/ä b".as_bytes());
        assert_eq!(ObjectKey::from_stored(&key.to_stored()), Some(key));
        for bad in [&b"nokey"[..], b"b\0", b"\0k", b"b\0\xff", b"b\0k\0k"] {
            assert_eq!(ObjectKey::from_stored(bad), None);
        }
    }
}
