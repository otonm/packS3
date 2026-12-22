//! The operations.

use crate::error;
use crate::limits::{Budget, hold};
use futures::StreamExt;
use s3s::dto::{
    Bucket, CopyObjectInput, CopyObjectOutput, CopyObjectResult, CopySource, DeleteObjectInput,
    DeleteObjectOutput, DeleteObjectsInput, DeleteObjectsOutput, DeletedObject, ETag,
    GetObjectInput, GetObjectOutput, HeadBucketInput, HeadBucketOutput, HeadObjectInput,
    HeadObjectOutput, ListBucketsInput, ListBucketsOutput, ListObjectsV2Input, ListObjectsV2Output,
    Object, PutObjectInput, PutObjectOutput, StreamingBlob, Timestamp,
};
use s3s::{S3, S3Error, S3Request, S3Response, S3Result, s3_error};
use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use store::{ObjectKey, Op, PutMode, PutOutcome, Reply, Store, StoreError, Vfs};
use tokio::sync::oneshot;

/// Most keys in a listing page or a `DeleteObjects` request.
const MAX_KEYS: usize = 1000;
const CONTENT_TYPE: &str = "binary/octet-stream";

pub(crate) struct Api<V: Vfs> {
    pub(crate) store: Arc<Store<V>>,
    pub(crate) buckets: Vec<String>,
    /// Bytes of uploads in memory.
    pub(crate) uploads: Budget,
    /// Bytes of downloads and copies in memory.
    pub(crate) downloads: Budget,
    /// Slots in the committer's queue.
    pub(crate) queue: Budget,
}

impl<V: Vfs> Api<V> {
    fn check_bucket(&self, bucket: &str) -> S3Result<()> {
        if self.buckets.iter().any(|known| known == bucket) {
            Ok(())
        } else {
            Err(s3_error!(NoSuchBucket))
        }
    }

    fn key(&self, bucket: &str, key: &str) -> S3Result<ObjectKey> {
        self.check_bucket(bucket)?;
        ObjectKey::new(bucket, key).map_err(|_| s3_error!(InvalidArgument, "invalid key"))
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

    /// Reads an object. The body keeps its share of the download memory.
    async fn read(&self, key: ObjectKey) -> S3Result<store::Object> {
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

    /// Reads an upload that will not be stored. A reply before the end would break the
    /// connection while the client is still sending.
    async fn discard(body: &mut StreamingBlob) -> S3Result<()> {
        while let Some(data) = body.next().await {
            data.map_err(error::upload)?;
        }
        Ok(())
    }
}

fn etag(etag: String) -> ETag {
    ETag::Strong(etag)
}

fn time(seconds: u32) -> Timestamp {
    let age = Duration::from_secs(seconds.into());
    UNIX_EPOCH.checked_add(age).unwrap_or(UNIX_EPOCH).into()
}

/// A token names the last key of a page. That key need not exist any more. Written in hex, because
/// a key can contain characters that XML cannot.
fn token(key: &str) -> String {
    let mut out = String::new();
    for byte in key.bytes() {
        // Writing to a string cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_token(token: &str) -> Option<String> {
    let digits = token.as_bytes().chunks(2);
    let bytes = digits.map(|pair| {
        let pair = std::str::from_utf8(pair).ok().filter(|p| p.len() == 2)?;
        u8::from_str_radix(pair, 16).ok()
    });
    String::from_utf8(bytes.collect::<Option<_>>()?).ok()
}

#[async_trait::async_trait]
impl<V: Vfs> S3 for Api<V> {
    async fn head_bucket(
        &self,
        req: S3Request<HeadBucketInput>,
    ) -> S3Result<S3Response<HeadBucketOutput>> {
        self.check_bucket(&req.input.bucket)?;
        Ok(S3Response::new(HeadBucketOutput::default()))
    }

    async fn list_buckets(
        &self,
        _req: S3Request<ListBucketsInput>,
    ) -> S3Result<S3Response<ListBucketsOutput>> {
        let bucket = |name: &String| Bucket {
            name: Some(name.clone()),
            // Not recorded, but clients expect a date.
            creation_date: Some(time(0)),
            ..Bucket::default()
        };
        Ok(S3Response::new(ListBucketsOutput {
            buckets: Some(self.buckets.iter().map(bucket).collect()),
            ..ListBucketsOutput::default()
        }))
    }

    async fn put_object(
        &self,
        req: S3Request<PutObjectInput>,
    ) -> S3Result<S3Response<PutObjectOutput>> {
        let input = req.input;
        let key = self.key(&input.bucket, &input.key)?;
        let mode = match &input.if_none_match {
            None => PutMode::Replace,
            Some(condition) if condition.is_any() => PutMode::IfAbsent,
            Some(_) => return Err(s3_error!(NotImplemented)),
        };
        if input.if_match.is_some() {
            return Err(s3_error!(NotImplemented));
        }
        let len = input
            .content_length
            .ok_or_else(|| s3_error!(MissingContentLength))?;
        let len = usize::try_from(len).map_err(|_| s3_error!(InvalidArgument))?;
        let mut body = input
            .body
            .unwrap_or_else(|| StreamingBlob::from_bytes(bytes::Bytes::new()));

        let reader = self.store.reader();
        if reader.is_read_only() {
            Self::discard(&mut body).await?;
            return Err(error::store(StoreError::ReadOnly));
        }
        if mode == PutMode::IfAbsent && reader.head(&key).is_some() {
            Self::discard(&mut body).await?;
            // A delete can have finished during a slow upload. PBS must not believe that the
            // chunk exists then, and tries again after a 409.
            return Err(if reader.head(&key).is_some() {
                s3_error!(PreconditionFailed)
            } else {
                s3_error!(ConditionalRequestConflict)
            });
        }

        let permit = self.uploads.reserve(len).await?;
        let mut data = Vec::with_capacity(len);
        // The checksum is only known to be right after the end of the stream.
        while let Some(part) = body.next().await {
            let part = part.map_err(error::upload)?;
            if part.len() > len.saturating_sub(data.len()) {
                return Err(s3_error!(IncompleteBody));
            }
            data.extend_from_slice(&part);
        }
        if data.len() != len {
            return Err(s3_error!(IncompleteBody));
        }
        let body = hold(data, permit);
        let put = |reply| Op::Put {
            key,
            body,
            mode,
            reply,
        };
        match self.commit(put).await? {
            PutOutcome::Stored { etag: tag, .. } => Ok(S3Response::new(PutObjectOutput {
                e_tag: Some(etag(tag)),
                ..PutObjectOutput::default()
            })),
            PutOutcome::AlreadyExists => Err(s3_error!(PreconditionFailed)),
        }
    }

    async fn get_object(
        &self,
        req: S3Request<GetObjectInput>,
    ) -> S3Result<S3Response<GetObjectOutput>> {
        let key = self.key(&req.input.bucket, &req.input.key)?;
        let object = self.read(key).await?;
        Ok(S3Response::new(GetObjectOutput {
            content_length: Some(object.info.size.into()),
            content_type: Some(CONTENT_TYPE.into()),
            e_tag: Some(etag(object.info.etag)),
            last_modified: Some(time(object.info.mtime)),
            body: Some(StreamingBlob::from_bytes(object.body)),
            ..GetObjectOutput::default()
        }))
    }

    async fn head_object(
        &self,
        req: S3Request<HeadObjectInput>,
    ) -> S3Result<S3Response<HeadObjectOutput>> {
        let key = self.key(&req.input.bucket, &req.input.key)?;
        let info = self.store.reader().head(&key);
        let info = info.ok_or_else(|| s3_error!(NoSuchKey))?;
        Ok(S3Response::new(HeadObjectOutput {
            content_length: Some(info.size.into()),
            content_type: Some(CONTENT_TYPE.into()),
            e_tag: Some(etag(info.etag)),
            last_modified: Some(time(info.mtime)),
            ..HeadObjectOutput::default()
        }))
    }

    async fn copy_object(
        &self,
        req: S3Request<CopyObjectInput>,
    ) -> S3Result<S3Response<CopyObjectOutput>> {
        let input = req.input;
        let conditional = input.if_match.is_some()
            || input.if_none_match.is_some()
            || input.copy_source_if_match.is_some()
            || input.copy_source_if_none_match.is_some()
            || input.copy_source_if_modified_since.is_some()
            || input.copy_source_if_unmodified_since.is_some();
        let CopySource::Bucket {
            bucket,
            key,
            version_id: None,
        } = &input.copy_source
        else {
            return Err(s3_error!(NotImplemented));
        };
        if conditional {
            return Err(s3_error!(NotImplemented));
        }
        let source = self.key(bucket, key)?;
        let key = self.key(&input.bucket, &input.key)?;
        // A damaged chunk is copied as it is. PBS keeps such copies for examination.
        let body = self.read(source).await?.body;
        let put = |reply| Op::Put {
            key,
            body,
            mode: PutMode::Replace,
            reply,
        };
        let PutOutcome::Stored { etag: tag, mtime } = self.commit(put).await? else {
            return Err(s3_error!(InternalError));
        };
        Ok(S3Response::new(CopyObjectOutput {
            copy_object_result: Some(CopyObjectResult {
                e_tag: Some(etag(tag)),
                last_modified: Some(time(mtime)),
                ..CopyObjectResult::default()
            }),
            ..CopyObjectOutput::default()
        }))
    }

    async fn delete_object(
        &self,
        req: S3Request<DeleteObjectInput>,
    ) -> S3Result<S3Response<DeleteObjectOutput>> {
        let keys = vec![self.key(&req.input.bucket, &req.input.key)?];
        self.commit(|reply| Op::Delete { keys, reply }).await?;
        Ok(S3Response::new(DeleteObjectOutput::default()))
    }

    async fn delete_objects(
        &self,
        req: S3Request<DeleteObjectsInput>,
    ) -> S3Result<S3Response<DeleteObjectsOutput>> {
        let (bucket, delete) = (req.input.bucket, req.input.delete);
        if delete.objects.len() > MAX_KEYS {
            return Err(s3_error!(MalformedXML, "more than {MAX_KEYS} keys"));
        }
        let keys = delete.objects.iter().map(|o| self.key(&bucket, &o.key));
        let keys = keys.collect::<S3Result<Vec<_>>>()?;
        self.commit(|reply| Op::Delete { keys, reply }).await?;
        let deleted = delete.objects.into_iter().map(|object| DeletedObject {
            key: Some(object.key),
            ..DeletedObject::default()
        });
        let quiet = delete.quiet.unwrap_or(false);
        Ok(S3Response::new(DeleteObjectsOutput {
            deleted: (!quiet).then(|| deleted.collect()),
            ..DeleteObjectsOutput::default()
        }))
    }

    async fn list_objects_v2(
        &self,
        req: S3Request<ListObjectsV2Input>,
    ) -> S3Result<S3Response<ListObjectsV2Output>> {
        let input = req.input;
        self.check_bucket(&input.bucket)?;
        if input.delimiter.is_some() {
            return Err(s3_error!(NotImplemented, "no delimiters"));
        }
        let max = input.max_keys.map_or(Ok(MAX_KEYS), usize::try_from);
        let max = max.map_err(|_| s3_error!(InvalidArgument))?.min(MAX_KEYS);
        let after = match &input.continuation_token {
            Some(token) => parse_token(token).ok_or_else(|| s3_error!(InvalidArgument))?,
            None => input.start_after.clone().unwrap_or_default(),
        };
        let prefix = input.prefix.as_deref().unwrap_or_default();
        let reader = self.store.reader();
        let page = reader.list(&input.bucket, prefix, &after, max);

        // An empty page has no key to continue from.
        let last = page.entries.last().filter(|_| page.truncated);
        let next = last.map(|entry| token(&entry.key));
        let contents = page.entries.into_iter().map(|entry| Object {
            key: Some(entry.key),
            size: Some(entry.size.into()),
            e_tag: Some(etag(entry.etag)),
            last_modified: Some(time(entry.mtime)),
            ..Object::default()
        });
        let contents: Vec<_> = contents.collect();
        Ok(S3Response::new(ListObjectsV2Output {
            name: Some(input.bucket),
            prefix: input.prefix,
            max_keys: i32::try_from(max).ok(),
            key_count: i32::try_from(contents.len()).ok(),
            is_truncated: Some(next.is_some()),
            continuation_token: input.continuation_token,
            next_continuation_token: next,
            start_after: input.start_after,
            contents: Some(contents),
            ..ListObjectsV2Output::default()
        }))
    }
}
