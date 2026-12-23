//! Reading objects. Runs on any thread, beside the committer.

use crate::error::StoreError;
use crate::format::{Record, Seed, Uuid};
use crate::index::{BucketUsage, Index, ListPage, Loc};
use crate::key::ObjectKey;
use crate::segment;
use crate::vfs::{Vfs, VfsFile};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Most segment files kept open for reading.
const MAX_HANDLES: usize = 64;

/// What the committer and the readers share.
pub(crate) struct Shared<V: Vfs> {
    pub(crate) vfs: V,
    pub(crate) uuid: Uuid,
    pub(crate) index: Index,
    pub(crate) read_only: AtomicBool,
    handles: Mutex<BTreeMap<u64, Handle<V::File>>>,
    damaged_reads: AtomicU64,
    pub(crate) stats: Mutex<Stats>,
}

/// Numbers for monitoring, as of the last batch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Batches committed since the start.
    pub batches: u64,
    /// Operations in them.
    pub operations: u64,
    /// Time spent on them.
    pub commit_time: Duration,
    /// Part of it spent waiting for new records to reach the disk.
    pub sync_time: Duration,
    /// Finished compactions.
    pub compactions: u64,
    /// Segments that hold records.
    pub segments: u64,
    /// Their size.
    pub segment_bytes: u64,
    /// Bytes in them that are still needed.
    pub live_bytes: u64,
}

struct Handle<F> {
    file: Arc<F>,
    used: Instant,
}

/// Properties of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    /// Size in bytes.
    pub size: u32,
    /// Modification time, Unix seconds.
    pub mtime: u32,
    /// Entity tag, without quotes.
    pub etag: String,
}

/// An object and its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// Properties.
    pub info: ObjectInfo,
    /// Content.
    pub body: Bytes,
}

impl<V: Vfs> Shared<V> {
    pub(crate) fn new(vfs: V, uuid: Uuid) -> Self {
        Self {
            vfs,
            uuid,
            index: Index::default(),
            read_only: AtomicBool::new(false),
            handles: Mutex::new(BTreeMap::new()),
            damaged_reads: AtomicU64::new(0),
            stats: Mutex::new(Stats::default()),
        }
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Acquire)
    }

    pub(crate) fn make_read_only(&self, why: &str) {
        if !self.read_only.swap(true, Ordering::AcqRel) {
            tracing::error!(
                why,
                "the store is now read-only: uploads and deleting are refused, restores still work. Fix the cause and restart"
            );
        }
    }

    pub(crate) fn segment_file(&self, id: u64) -> io::Result<Arc<V::File>> {
        if let Some(handle) = self.handles.lock().get_mut(&id) {
            handle.used = Instant::now();
            return Ok(Arc::clone(&handle.file));
        }
        // Opening can take seconds while a disk spins up. Other reads must not wait for that.
        let file = Arc::new(self.vfs.open_read(&segment::path(id))?);
        let mut handles = self.handles.lock();
        if handles.len() >= MAX_HANDLES {
            let oldest = handles.iter().min_by_key(|(_, handle)| handle.used);
            if let Some(id) = oldest.map(|(id, _)| *id) {
                handles.remove(&id);
            }
        }
        let handle = Handle {
            file: Arc::clone(&file),
            used: Instant::now(),
        };
        handles.insert(id, handle);
        Ok(file)
    }

    /// Closes a segment that is about to be removed. False if it is being read right now.
    pub(crate) fn release_segment(&self, id: u64) -> bool {
        let mut handles = self.handles.lock();
        let busy = handles
            .get(&id)
            .is_some_and(|handle| Arc::strong_count(&handle.file) > 1);
        if !busy {
            handles.remove(&id);
        }
        !busy
    }

    /// Reads a record as it is stored. The flag tells whether header and checksum are right.
    pub(crate) fn read_record(&self, key: &ObjectKey, loc: Loc) -> io::Result<(Bytes, bool)> {
        let id = u64::from(loc.segment);
        let expected = Record {
            key: key.clone(),
            offset: loc.offset,
            payload_len: loc.len,
            mtime: loc.mtime,
            payload_crc: 0,
        };
        let head = expected.payload_offset().saturating_sub(loc.offset.into());
        let head = usize::try_from(head).map_err(io::Error::other)?;
        let len = expected.end().saturating_sub(loc.offset.into());
        let mut buf = vec![0; usize::try_from(len).map_err(io::Error::other)?];
        self.segment_file(id)?
            .read_exact_at(&mut buf, loc.offset.into())?;
        let mut body = Bytes::from(buf);
        let head = body.split_to(head);
        let seed = Seed::new(&self.uuid, id);
        let intact = Record::decode_head(&head, seed, loc.offset.into()).is_some_and(|(r, _)| {
            r.key == *key && r.payload_len == loc.len && r.payload_crc == crc32c::crc32c(&body)
        });
        Ok((body, intact))
    }
}

/// Read access to a store. Clones are cheap.
pub struct Reader<V: Vfs> {
    pub(crate) shared: Arc<Shared<V>>,
}

impl<V: Vfs> Clone for Reader<V> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<V: Vfs> Reader<V> {
    /// Reads an object. A damaged chunk is returned as stored, so that PBS notices and replaces it.
    ///
    /// # Errors
    /// If the disk fails, or if an object that is not a chunk is damaged.
    pub fn get(&self, key: &ObjectKey) -> Result<Option<Object>, StoreError> {
        // Compaction can remove a segment between the lookup and the read. The index then
        // already has the new position.
        let mut attempts = 0_u8;
        loop {
            let Some(found) = self.shared.index.get(key) else {
                return Ok(None);
            };
            let (body, intact) = match self.shared.read_record(key, found.loc) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && attempts < 3 => {
                    attempts = attempts.saturating_add(1);
                    continue;
                }
                result => result?,
            };
            if !intact {
                self.shared.damaged_reads.fetch_add(1, Ordering::Relaxed);
                let (segment, offset) = (found.loc.segment, found.loc.offset);
                tracing::error!(
                    key = key.key(),
                    segment,
                    offset,
                    "a stored object is damaged: verify the datastore in PBS, or make a new backup in Home Assistant"
                );
                if key.chunk_ref().is_none() {
                    return Err(StoreError::Damaged);
                }
            }
            let info = ObjectInfo {
                size: found.loc.len,
                mtime: found.loc.mtime,
                etag: found.etag,
            };
            return Ok(Some(Object { info, body }));
        }
    }

    /// Looks up an object without reading it.
    #[must_use]
    pub fn head(&self, key: &ObjectKey) -> Option<ObjectInfo> {
        self.shared.index.get(key).map(|found| ObjectInfo {
            size: found.loc.len,
            mtime: found.loc.mtime,
            etag: found.etag,
        })
    }

    /// Up to `max` objects whose keys start with `prefix` and come after `after`. No disk access.
    #[must_use]
    pub fn list(&self, bucket: &str, prefix: &str, after: &str, max: usize) -> ListPage {
        self.shared.index.list(bucket, prefix, after, max)
    }

    /// Number of objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.shared.index.len()
    }

    /// What each bucket holds. No disk access.
    #[must_use]
    pub fn usage(&self) -> Vec<BucketUsage> {
        self.shared.index.usage()
    }

    /// Free space for new data.
    ///
    /// # Errors
    /// If the filesystem does not tell.
    pub fn free_bytes(&self) -> io::Result<u64> {
        self.shared.vfs.free_bytes()
    }

    /// Whether the store refuses changes.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.shared.is_read_only()
    }

    /// Number of reads that found damage.
    #[must_use]
    pub fn damaged_reads(&self) -> u64 {
        self.shared.damaged_reads.load(Ordering::Relaxed)
    }

    /// Numbers for monitoring.
    #[must_use]
    pub fn stats(&self) -> Stats {
        *self.shared.stats.lock()
    }

    /// Closes files that were not read for `age`, so that disks can stop. Returns how many stay
    /// open.
    #[must_use]
    pub fn close_idle_files(&self, age: Duration) -> usize {
        let mut handles = self.shared.handles.lock();
        handles.retain(|_, handle| handle.used.elapsed() < age);
        handles.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realfs::RealFs;
    use crate::{Engine, ObjectKey, Op, Options, PutMode};

    #[test]
    fn a_segment_is_not_released_while_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(segment::DIR)).unwrap();
        std::fs::write(dir.path().join(segment::path(1)), b"x").unwrap();
        let shared = Shared::new(RealFs::new(dir.path()), [0; 16]);
        assert!(shared.release_segment(1), "not open at all");
        let reading = shared.segment_file(1).unwrap();
        assert!(!shared.release_segment(1));
        drop(reading);
        assert!(shared.release_segment(1));
    }

    #[test]
    fn a_dead_segment_is_removed_once_nobody_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        for name in [segment::DIR, crate::deletelog::DIR] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let fs = RealFs::new(dir.path());
        crate::create_store(&fs, [1; 16], 1).unwrap();
        // Every record gets a segment of its own.
        let options = Options {
            segment_records: 1,
            ..Options::default()
        };
        let mut engine = Engine::open(fs, options).unwrap();
        let mut put = |body: &'static [u8]| {
            engine.apply_batch(vec![Op::Put {
                key: ObjectKey::new("b", "k").unwrap(),
                body: body.into(),
                mode: PutMode::Replace,
                reply: Box::new(|result| assert!(result.is_ok())),
            }]);
            engine.reader()
        };
        let first = dir.path().join(segment::path(1));
        let reading = put(b"1").shared.segment_file(1).unwrap();
        put(b"2");
        put(b"3");
        assert!(first.exists());
        drop(reading);
        put(b"4");
        assert!(!first.exists());
        // Without another change, the next look for something to compact does it.
        let fifth = dir.path().join(segment::path(5));
        let reading = put(b"5").shared.segment_file(5).unwrap();
        put(b"6");
        assert_eq!(engine.compact(), None);
        assert!(fifth.exists() && engine.wants_compaction());
        drop(reading);
        assert_eq!(engine.compact(), None);
        assert!(!fifth.exists() && !engine.wants_compaction());
    }
}
