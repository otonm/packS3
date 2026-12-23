//! All changes to objects, and objects that are uploaded in parts.
//!
//! The store limits an object to 256 MiB. A larger one consists of parts, which are ordinary
//! objects in a bucket that clients cannot name:
//!
//! - `upload/<id>/<bucket>/<key>`: an unfinished upload. Empty.
//! - `part/<id>/<number>`: a part.
//! - `large/<bucket>/<key>`: a finished object, as a list of its parts. Writing this makes the
//!   object visible, and it wins over an ordinary object with the same key.

use crate::error;
use crate::limits::{Budget, hold};
use bytes::Bytes;
use futures::SinkExt;
use futures::channel::mpsc::channel;
use parking_lot::Mutex;
use rustix::rand::{GetRandomFlags, getrandom};
use s3s::dto::StreamingBlob;
use s3s::{S3Error, S3Result, s3_error};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::Arc;
use store::{
    BucketUsage, ListEntry, Object, ObjectKey, Op, PutMode, PutOutcome, Reply, Store, StoreError,
    Vfs,
};
use tokio::sync::{RwLock, oneshot};

/// Not a valid bucket name, so that no request can reach it.
const HIDDEN: &str = "+large";
/// Most parts of an upload.
pub(crate) const MAX_PARTS: u32 = 10_000;
/// Seconds after which an upload without new parts is given up.
const ABANDONED: u64 = 24 * 60 * 60;
const PAGE: usize = 1000;
/// Objects of a removed bucket that are deleted at once.
const REMOVED: usize = 50_000;

/// A finished object.
#[derive(Debug)]
pub(crate) struct Large {
    contents: Contents,
    pub(crate) size: u64,
    pub(crate) mtime: u32,
}

/// What is stored about it.
#[derive(Debug, Serialize, Deserialize)]
struct Contents {
    upload: String,
    /// Number and size of each part.
    parts: Vec<(u32, u32)>,
}

impl Large {
    fn new(contents: Contents, mtime: u32) -> Self {
        Self {
            size: contents
                .parts
                .iter()
                .map(|(_, size)| u64::from(*size))
                .sum(),
            contents,
            mtime,
        }
    }

    /// Different for every upload.
    pub(crate) fn etag(&self) -> String {
        format!("{}-{}", self.contents.upload, self.contents.parts.len())
    }

    fn parts(&self) -> impl Iterator<Item = S3Result<ObjectKey>> {
        let parts = self.contents.parts.iter();
        parts.map(|(number, _)| part_key(&self.contents.upload, *number))
    }
}

/// One page of a listing.
pub(crate) struct Page {
    pub(crate) entries: Vec<Entry>,
    pub(crate) truncated: bool,
}

pub(crate) struct Entry {
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) mtime: u32,
    pub(crate) etag: String,
}

/// The objects of a store, large and ordinary ones.
pub struct Objects<V: Vfs> {
    store: Arc<Store<V>>,
    /// Bytes of downloads and copies in memory.
    downloads: Budget,
    /// Slots in the committer's queue.
    queue: Budget,
    /// Finished large objects by bucket and key.
    large: Mutex<BTreeMap<(String, String), Arc<Large>>>,
    /// Whether some of them could not be read. Their parts must stay.
    unreadable: bool,
    /// Held exclusively by changes to large objects, and shared by all others. Changes that need
    /// more than one step run on a task of their own, because a request ends at any point if its
    /// client disconnects.
    order: RwLock<()>,
}

fn hidden(key: &str) -> S3Result<ObjectKey> {
    ObjectKey::new(HIDDEN, key).map_err(|_| s3_error!(InvalidArgument, "the key is too long"))
}

fn upload_key(id: &str, key: &ObjectKey) -> S3Result<ObjectKey> {
    hidden(&format!("upload/{id}/{}/{}", key.bucket(), key.key()))
}

fn part_key(id: &str, number: u32) -> S3Result<ObjectKey> {
    hidden(&format!("part/{id}/{number:05}"))
}

fn large_key(key: &ObjectKey) -> S3Result<ObjectKey> {
    hidden(&format!("large/{}/{}", key.bucket(), key.key()))
}

fn name(key: &ObjectKey) -> (String, String) {
    (key.bucket().to_owned(), key.key().to_owned())
}

fn new_id() -> S3Result<String> {
    let mut bytes = [0_u8; 16];
    // Up to 256 bytes always come at once.
    getrandom(&mut bytes, GetRandomFlags::empty()).map_err(S3Error::internal_error)?;
    let mut id = String::new();
    for byte in bytes {
        // Writing to a string cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

/// Runs something to its end, even if the client disconnects.
async fn detached<T: Send + 'static>(
    change: impl Future<Output = S3Result<T>> + Send + 'static,
) -> S3Result<T> {
    tokio::spawn(change)
        .await
        .map_err(S3Error::internal_error)?
}

impl<V: Vfs> Objects<V> {
    /// Reads which large objects there are.
    pub(crate) fn new(store: Arc<Store<V>>, downloads: Budget, queue: Budget) -> Self {
        let mut objects = Self {
            store,
            downloads,
            queue,
            large: Mutex::default(),
            unreadable: false,
            order: RwLock::new(()),
        };
        for entry in objects.hidden_entries("large/") {
            let Some((bucket, key)) = entry.key.split_once('/').and_then(|(_, name)| {
                let (bucket, key) = name.split_once('/')?;
                Some((bucket.to_owned(), key.to_owned()))
            }) else {
                continue;
            };
            let found = hidden(&entry.key).ok().and_then(|key| {
                let object = objects.store.reader().get(&key).ok()??;
                serde_json::from_slice(&object.body).ok()
            });
            if let Some(contents) = found {
                let large = Arc::new(Large::new(contents, entry.mtime));
                objects.large.get_mut().insert((bucket, key), large);
            } else {
                tracing::error!(
                    bucket,
                    key,
                    "the list of parts of this object is damaged, so it cannot be restored: delete it and make a new backup"
                );
                objects.unreadable = true;
            }
        }
        objects
    }

    pub(crate) fn store(&self) -> &Store<V> {
        &self.store
    }

    pub(crate) fn large(&self, key: &ObjectKey) -> Option<Arc<Large>> {
        self.large.lock().get(&name(key)).cloned()
    }

    pub(crate) fn exists(&self, key: &ObjectKey) -> bool {
        self.large(key).is_some() || self.store.reader().head(key).is_some()
    }

    fn hidden_entries(&self, prefix: &str) -> Vec<ListEntry> {
        let mut entries: Vec<ListEntry> = Vec::new();
        loop {
            let after = entries.last().map_or("", |entry| entry.key.as_str());
            let page = self.store.reader().list(HIDDEN, prefix, after, PAGE);
            entries.extend(page.entries);
            if !page.truncated {
                return entries;
            }
        }
    }

    /// Queues a change and waits until it is durable.
    async fn commit<T: Send + 'static>(&self, op: impl FnOnce(Reply<T>) -> Op) -> S3Result<T> {
        // One slot per place in the queue, so that `submit` never finds it full.
        let slot = self.queue.reserve(1).await?;
        let (sender, receiver) = oneshot::channel();
        let reply = move |result| {
            drop(slot);
            // Nobody listens if the client has gone. The change is made anyway.
            let _ = sender.send(result);
        };
        self.store
            .submit(op(Box::new(reply)))
            .map_err(error::store)?;
        let result = receiver.await.unwrap_or(Err(StoreError::ShuttingDown));
        result.map_err(error::store)
    }

    async fn commit_put(&self, key: ObjectKey, body: Bytes, mode: PutMode) -> S3Result<PutOutcome> {
        let put = |reply| Op::Put {
            key,
            body,
            mode,
            reply,
        };
        self.commit(put).await
    }

    async fn commit_delete(&self, keys: Vec<ObjectKey>) -> S3Result<()> {
        self.commit(|reply| Op::Delete { keys, reply }).await
    }

    /// Removes what nobody can see any more. If that fails, [`Self::clean_up`] does it later.
    async fn discard(&self, keys: Vec<ObjectKey>) {
        if !keys.is_empty() && self.commit_delete(keys).await.is_err() {
            tracing::warn!(
                "cannot remove parts that are not needed any more, trying again within an hour"
            );
        }
    }

    /// Stores an ordinary object.
    pub(crate) async fn put(
        self: &Arc<Self>,
        key: ObjectKey,
        body: Bytes,
        mode: PutMode,
    ) -> S3Result<PutOutcome> {
        {
            let _shared = self.order.read().await;
            if self.large(&key).is_none() {
                return self.commit_put(key, body, mode).await;
            }
        }
        if mode == PutMode::IfAbsent {
            return Ok(PutOutcome::AlreadyExists);
        }
        let this = Arc::clone(self);
        detached(async move {
            let _exclusive = this.order.write().await;
            let outcome = this.commit_put(key.clone(), body, mode).await?;
            // Until this is done, the large object is the one that counts.
            if let Some(old) = this.large(&key) {
                this.commit_delete(vec![large_key(&key)?]).await?;
                this.large.lock().remove(&name(&key));
                this.discard(old.parts().collect::<S3Result<_>>()?).await;
            }
            Ok(outcome)
        })
        .await
    }

    /// Removes objects of either kind. Keys that do not exist are fine.
    pub(crate) async fn delete(self: &Arc<Self>, keys: Vec<ObjectKey>) -> S3Result<()> {
        // Always, because a damaged list of parts is not in the map.
        let lists = keys.iter().filter_map(|key| large_key(key).ok());
        let all: Vec<_> = keys.iter().cloned().chain(lists).collect();
        {
            let _shared = self.order.read().await;
            if keys.iter().all(|key| self.large(key).is_none()) {
                return self.commit_delete(all).await;
            }
        }
        let this = Arc::clone(self);
        detached(async move {
            let _exclusive = this.order.write().await;
            this.commit_delete(all).await?;
            let mut parts = Vec::new();
            for key in &keys {
                let old = this.large.lock().remove(&name(key));
                if let Some(old) = old {
                    parts.extend(old.parts().collect::<S3Result<Vec<_>>>()?);
                }
            }
            this.discard(parts).await;
            Ok(())
        })
        .await
    }

    /// Starts an upload in parts and returns its id.
    pub(crate) async fn start_upload(&self, key: &ObjectKey) -> S3Result<String> {
        let id = new_id()?;
        // Fails now and not at the end if the key is too long.
        large_key(key)?;
        let upload = upload_key(&id, key)?;
        self.commit_put(upload, Bytes::new(), PutMode::IfAbsent)
            .await?;
        Ok(id)
    }

    fn check_upload(&self, id: &str, key: &ObjectKey) -> S3Result<()> {
        // After a crash, the entry of a finished upload can still be there.
        let finished = |large: &Arc<Large>| large.contents.upload == id;
        let open = self.store.reader().head(&upload_key(id, key)?).is_some();
        if !open || self.large.lock().values().any(finished) {
            return Err(s3_error!(NoSuchUpload));
        }
        Ok(())
    }

    /// Stores a part and returns its entity tag.
    pub(crate) async fn put_part(
        self: &Arc<Self>,
        key: ObjectKey,
        id: String,
        number: u32,
        body: Bytes,
    ) -> S3Result<String> {
        let this = Arc::clone(self);
        detached(async move {
            // The parts of a finished object must never change.
            let _shared = this.order.read().await;
            this.check_upload(&id, &key)?;
            let part = part_key(&id, number)?;
            match this.commit_put(part, body, PutMode::Replace).await? {
                PutOutcome::Stored { etag, .. } => Ok(etag),
                PutOutcome::AlreadyExists => Err(s3_error!(InternalError)),
            }
        })
        .await
    }

    /// Makes an object of parts, given with their entity tags, and returns its entity tag.
    pub(crate) async fn finish_upload(
        self: &Arc<Self>,
        key: ObjectKey,
        id: String,
        parts: Vec<(u32, String)>,
    ) -> S3Result<String> {
        let this = Arc::clone(self);
        detached(async move {
            let _exclusive = this.order.write().await;
            let old = this.large(&key);
            if let Some(old) = &old
                && old.contents.upload == id
            {
                // The answer to an earlier request was lost.
                return Ok(old.etag());
            }
            this.check_upload(&id, &key)?;
            if parts.is_empty() {
                return Err(s3_error!(MalformedXML, "no parts"));
            }
            if !parts.is_sorted_by(|(a, _), (b, _)| a < b) {
                return Err(s3_error!(InvalidPartOrder));
            }
            let mut contents = Contents {
                upload: id,
                parts: Vec::with_capacity(parts.len()),
            };
            for (number, etag) in parts {
                let part = this
                    .store
                    .reader()
                    .head(&part_key(&contents.upload, number)?);
                let part = part.filter(|part| part.etag == etag);
                let part = part.ok_or_else(|| s3_error!(InvalidPart))?;
                contents.parts.push((number, part.size));
            }

            let list = serde_json::to_vec(&contents).map_err(S3Error::internal_error)?;
            let stored = this.commit_put(large_key(&key)?, list.into(), PutMode::Replace);
            let PutOutcome::Stored { mtime, .. } = stored.await? else {
                return Err(s3_error!(InternalError));
            };
            // The object is durable. What follows only tidies up.
            let new = Arc::new(Large::new(contents, mtime));
            this.large.lock().insert(name(&key), Arc::clone(&new));
            let used: BTreeSet<_> = new.parts().collect::<S3Result<_>>()?;
            let mut unneeded = vec![upload_key(&new.contents.upload, &key)?, key];
            for part in this.hidden_entries(&format!("part/{}/", new.contents.upload)) {
                unneeded.push(hidden(&part.key)?);
            }
            unneeded.retain(|key| !used.contains(key));
            if let Some(old) = old {
                unneeded.extend(old.parts().collect::<S3Result<Vec<_>>>()?);
            }
            this.discard(unneeded).await;
            Ok(new.etag())
        })
        .await
    }

    /// Gives up an upload.
    pub(crate) async fn abort_upload(self: &Arc<Self>, key: ObjectKey, id: String) -> S3Result<()> {
        let this = Arc::clone(self);
        detached(async move {
            let _exclusive = this.order.write().await;
            this.check_upload(&id, &key)?;
            let mut keys = vec![upload_key(&id, &key)?];
            for part in this.hidden_entries(&format!("part/{id}/")) {
                keys.push(hidden(&part.key)?);
            }
            this.commit_delete(keys).await
        })
        .await
    }

    /// Deletes everything in a bucket. Nobody may use the bucket meanwhile.
    ///
    /// # Errors
    /// If the store does not accept changes. A part may be deleted then.
    pub async fn remove_bucket(self: &Arc<Self>, bucket: &str) -> S3Result<()> {
        let key = |key: &str| ObjectKey::new(bucket, key).map_err(S3Error::internal_error);
        // From the store and not from the map, because damaged lists of parts are not in the map.
        let prefix = format!("large/{bucket}/");
        let lists = self.hidden_entries(&prefix);
        let large = lists
            .iter()
            .filter_map(|entry| entry.key.strip_prefix(&prefix));
        self.delete(large.map(key).collect::<S3Result<_>>()?)
            .await?;
        loop {
            let page = self.store.reader().list(bucket, "", "", REMOVED);
            let keys = page.entries.iter().map(|entry| key(&entry.key));
            self.delete(keys.collect::<S3Result<_>>()?).await?;
            if !page.truncated {
                break;
            }
        }
        for upload in self.hidden_entries("upload/") {
            let mut parts = upload.key.splitn(4, '/').skip(1);
            if let (Some(id), Some(of), Some(name)) = (parts.next(), parts.next(), parts.next())
                && of == bucket
            {
                self.abort_upload(key(name)?, id.to_owned()).await?;
            }
        }
        Ok(())
    }

    /// Removes uploads that were given up, and what a crash left behind. `now` is in Unix seconds.
    ///
    /// # Errors
    /// If the store does not accept changes.
    pub async fn clean_up(self: &Arc<Self>, now: u64) -> S3Result<()> {
        if self.unreadable {
            tracing::warn!(
                "unfinished uploads are not removed, because the list of parts of an object is damaged, see the error at the start"
            );
            return Ok(());
        }
        let this = Arc::clone(self);
        detached(async move {
            let _exclusive = this.order.write().await;
            let mut needed = BTreeSet::new();
            let mut finished = BTreeSet::new();
            let mut unneeded = Vec::new();
            for ((bucket, key), large) in &*this.large.lock() {
                for part in large.parts() {
                    needed.insert(part?.key().to_owned());
                }
                finished.insert(large.contents.upload.clone());
                // An ordinary object that this one replaced.
                if let Ok(key) = ObjectKey::new(bucket, key)
                    && this.store.reader().head(&key).is_some()
                {
                    unneeded.push(key);
                }
            }
            let id = |key: &str| key.split('/').nth(1).unwrap_or_default().to_owned();
            let (uploads, parts) = (this.hidden_entries("upload/"), this.hidden_entries("part/"));
            let mut active: BTreeMap<String, u32> = BTreeMap::new();
            for upload in &uploads {
                active.insert(id(&upload.key), upload.mtime);
            }
            for part in &parts {
                if let Some(last) = active.get_mut(&id(&part.key)) {
                    *last = part.mtime.max(*last);
                }
            }
            active.retain(|id, last| {
                !finished.contains(id) && u64::from(*last).saturating_add(ABANDONED) > now
            });
            for entry in uploads.iter().chain(&parts) {
                if !needed.contains(&entry.key) && !active.contains_key(&id(&entry.key)) {
                    unneeded.push(hidden(&entry.key)?);
                }
            }
            if unneeded.is_empty() {
                return Ok(());
            }
            tracing::info!(objects = unneeded.len(), "removing unfinished uploads");
            this.commit_delete(unneeded).await
        })
        .await
    }

    /// Reads an ordinary object. The body keeps its share of the download memory.
    pub(crate) async fn read(&self, key: ObjectKey) -> S3Result<Object> {
        let info = self.store.reader().head(&key);
        let size = info.ok_or_else(|| s3_error!(NoSuchKey))?.size;
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        let permit = self.downloads.reserve(size).await?;
        let store = Arc::clone(&self.store);
        // The permit goes along, because the read continues if the client disconnects.
        let read = tokio::task::spawn_blocking(move || {
            let mut object = store.reader().get(&key)?;
            if let Some(object) = &mut object {
                object.body = hold(std::mem::take(&mut object.body), permit);
            }
            Ok(object)
        });
        let object = read.await.map_err(S3Error::internal_error)?;
        object
            .map_err(error::store)?
            .ok_or_else(|| s3_error!(NoSuchKey))
    }

    /// Reads a large object part by part. An error ends the stream early, which the client notices.
    pub(crate) fn read_large(self: &Arc<Self>, large: Arc<Large>) -> StreamingBlob {
        let (mut sender, receiver) = channel::<S3Result<Bytes>>(0);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            for part in large.parts() {
                let read = async { Ok(this.read(part?).await?.body) };
                let body = read.await;
                let failed = body.is_err();
                if sender.send(body).await.is_err() || failed {
                    break;
                }
            }
        });
        StreamingBlob::wrap(receiver)
    }

    /// Up to `max` objects of both kinds whose keys start with `prefix` and come after `after`.
    pub(crate) fn list(&self, bucket: &str, prefix: &str, after: &str, max: usize) -> Page {
        let page = self.store.reader().list(bucket, prefix, after, max);
        let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
        for entry in page.entries {
            let object = Entry {
                key: entry.key.clone(),
                size: entry.size.into(),
                mtime: entry.mtime,
                etag: entry.etag,
            };
            entries.insert(entry.key, object);
        }
        // ponytail: looks at all large objects for every page. Use a range if there are thousands.
        for ((of, key), large) in &*self.large.lock() {
            if of == bucket && key.starts_with(prefix) && key.as_str() > after {
                let object = Entry {
                    key: key.clone(),
                    size: large.size,
                    mtime: large.mtime,
                    etag: large.etag(),
                };
                entries.insert(key.clone(), object);
            }
        }
        // If the store had more, its page was full, so nothing after that page's end is kept here.
        let truncated = page.truncated || entries.len() > max;
        let entries = entries.into_values().take(max).collect();
        Page { entries, truncated }
    }

    /// What each bucket holds, and the size of unfinished uploads. No disk access.
    #[must_use]
    pub fn usage(&self) -> (Vec<BucketUsage>, u64) {
        let mut usage = self.store.reader().usage();
        usage.retain(|bucket| bucket.name != HIDDEN);
        let mut finished = BTreeSet::new();
        for ((name, _), large) in &*self.large.lock() {
            finished.insert(large.contents.upload.clone());
            if !usage.iter().any(|bucket| bucket.name == *name) {
                usage.push(BucketUsage {
                    name: name.clone(),
                    objects: 0,
                    bytes: 0,
                    datastores: Vec::new(),
                });
            }
            for bucket in usage.iter_mut().filter(|bucket| bucket.name == *name) {
                bucket.objects = bucket.objects.saturating_add(1);
                bucket.bytes = bucket.bytes.saturating_add(large.size);
            }
        }
        let parts = self.hidden_entries("part/").into_iter();
        let unfinished = parts.filter(|part| {
            let id = part.key.split('/').nth(1).unwrap_or_default();
            !finished.contains(id)
        });
        (usage, unfinished.map(|part| u64::from(part.size)).sum())
    }
}
