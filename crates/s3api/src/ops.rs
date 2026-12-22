//! The operations.

use crate::MAX_OBJECT;
use crate::access::Buckets;
use crate::error;
use crate::large::{MAX_PARTS, Objects};
use crate::limits::{Budget, hold};
use bytes::Bytes;
use futures::StreamExt;
use s3s::dto::{
    AbortMultipartUploadInput, AbortMultipartUploadOutput, Bucket, CompleteMultipartUploadInput,
    CompleteMultipartUploadOutput, CopyObjectInput, CopyObjectOutput, CopyObjectResult, CopySource,
    CreateMultipartUploadInput, CreateMultipartUploadOutput, DeleteObjectInput, DeleteObjectOutput,
    DeleteObjectsInput, DeleteObjectsOutput, DeletedObject, ETag, GetObjectInput, GetObjectOutput,
    HeadBucketInput, HeadBucketOutput, HeadObjectInput, HeadObjectOutput, ListBucketsInput,
    ListBucketsOutput, ListObjectsV2Input, ListObjectsV2Output, Object, PutObjectInput,
    PutObjectOutput, StreamingBlob, Timestamp, UploadPartInput, UploadPartOutput,
};
use s3s::{S3, S3Request, S3Response, S3Result, s3_error};
use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use store::{ObjectKey, PutMode, PutOutcome, StoreError, Vfs};

/// Most keys in a listing page or a `DeleteObjects` request.
const MAX_KEYS: usize = 1000;
const CONTENT_TYPE: &str = "binary/octet-stream";

pub(crate) struct Api<V: Vfs> {
    pub(crate) objects: Arc<Objects<V>>,
    pub(crate) buckets: Buckets,
    /// Bytes of uploads in memory.
    pub(crate) uploads: Budget,
}

impl<V: Vfs> Api<V> {
    fn key(&self, bucket: &str, key: &str) -> S3Result<ObjectKey> {
        self.buckets.check_exists(bucket)?;
        ObjectKey::new(bucket, key).map_err(|_| s3_error!(InvalidArgument, "invalid key"))
    }

    /// Reads an upload that will not be stored. A reply before the end would break the
    /// connection while the client is still sending.
    async fn discard(body: &mut StreamingBlob) -> S3Result<()> {
        while let Some(data) = body.next().await {
            data.map_err(error::upload)?;
        }
        Ok(())
    }

    /// Reads an upload into memory and checks it.
    async fn receive(&self, mut body: StreamingBlob, len: usize) -> S3Result<Bytes> {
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
        Ok(hold(data, permit))
    }
}

fn length(announced: Option<i64>) -> S3Result<usize> {
    let len = announced.ok_or_else(|| s3_error!(MissingContentLength))?;
    usize::try_from(len).map_err(|_| s3_error!(InvalidArgument))
}

fn empty() -> StreamingBlob {
    StreamingBlob::from_bytes(Bytes::new())
}

fn part_number(number: i32) -> S3Result<u32> {
    let number = u32::try_from(number).ok();
    let number = number.filter(|number| (1..=MAX_PARTS).contains(number));
    number.ok_or_else(|| s3_error!(InvalidArgument, "parts have numbers from 1 to {MAX_PARTS}"))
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
        self.buckets.check_exists(&req.input.bucket)?;
        Ok(S3Response::new(HeadBucketOutput::default()))
    }

    async fn list_buckets(
        &self,
        req: S3Request<ListBucketsInput>,
    ) -> S3Result<S3Response<ListBucketsOutput>> {
        let bucket = |name: &str| Bucket {
            name: Some(name.to_owned()),
            // Not recorded, but clients expect a date.
            creation_date: Some(time(0)),
            ..Bucket::default()
        };
        let own = self.buckets.of(req.credentials.as_ref());
        Ok(S3Response::new(ListBucketsOutput {
            buckets: Some(own.map(bucket).collect()),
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
        let len = length(input.content_length)?;
        let mut body = input.body.unwrap_or_else(empty);

        let reader = self.objects.store().reader();
        if reader.is_read_only() {
            Self::discard(&mut body).await?;
            return Err(error::store(StoreError::ReadOnly));
        }
        if mode == PutMode::IfAbsent && self.objects.exists(&key) {
            Self::discard(&mut body).await?;
            // A delete can have finished during a slow upload. PBS must not believe that the
            // chunk exists then, and tries again after a 409.
            return Err(if self.objects.exists(&key) {
                s3_error!(PreconditionFailed)
            } else {
                s3_error!(ConditionalRequestConflict)
            });
        }

        let body = self.receive(body, len).await?;
        match self.objects.put(key, body, mode).await? {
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
        if let Some(large) = self.objects.large(&key) {
            return Ok(S3Response::new(GetObjectOutput {
                content_length: i64::try_from(large.size).ok(),
                content_type: Some(CONTENT_TYPE.into()),
                e_tag: Some(etag(large.etag())),
                last_modified: Some(time(large.mtime)),
                body: Some(self.objects.read_large(large)),
                ..GetObjectOutput::default()
            }));
        }
        let object = self.objects.read(key).await?;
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
        if let Some(large) = self.objects.large(&key) {
            return Ok(S3Response::new(HeadObjectOutput {
                content_length: i64::try_from(large.size).ok(),
                content_type: Some(CONTENT_TYPE.into()),
                e_tag: Some(etag(large.etag())),
                last_modified: Some(time(large.mtime)),
                ..HeadObjectOutput::default()
            }));
        }
        let info = self.objects.store().reader().head(&key);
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
        self.buckets.check_key(req.credentials.as_ref(), bucket)?;
        let source = self.key(bucket, key)?;
        let key = self.key(&input.bucket, &input.key)?;
        if self.objects.large(&source).is_some() {
            return Err(s3_error!(NotImplemented, "too large to copy"));
        }
        // A damaged chunk is copied as it is. PBS keeps such copies for examination.
        let body = self.objects.read(source).await?.body;
        let stored = self.objects.put(key, body, PutMode::Replace).await?;
        let PutOutcome::Stored { etag: tag, mtime } = stored else {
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
        self.objects.delete(keys).await?;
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
        self.objects.delete(keys).await?;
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

    async fn create_multipart_upload(
        &self,
        req: S3Request<CreateMultipartUploadInput>,
    ) -> S3Result<S3Response<CreateMultipartUploadOutput>> {
        let (bucket, key) = (req.input.bucket, req.input.key);
        let id = self.objects.start_upload(&self.key(&bucket, &key)?).await?;
        Ok(S3Response::new(CreateMultipartUploadOutput {
            bucket: Some(bucket),
            key: Some(key),
            upload_id: Some(id),
            ..CreateMultipartUploadOutput::default()
        }))
    }

    async fn upload_part(
        &self,
        req: S3Request<UploadPartInput>,
    ) -> S3Result<S3Response<UploadPartOutput>> {
        let input = req.input;
        let key = self.key(&input.bucket, &input.key)?;
        let number = part_number(input.part_number)?;
        let len = length(input.content_length)?;
        if u64::try_from(len).map_or(true, |len| len > MAX_OBJECT) {
            return Err(s3_error!(EntityTooLarge));
        }
        let body = self.receive(input.body.unwrap_or_else(empty), len).await?;
        let part = self.objects.put_part(key, input.upload_id, number, body);
        Ok(S3Response::new(UploadPartOutput {
            e_tag: Some(etag(part.await?)),
            ..UploadPartOutput::default()
        }))
    }

    async fn complete_multipart_upload(
        &self,
        req: S3Request<CompleteMultipartUploadInput>,
    ) -> S3Result<S3Response<CompleteMultipartUploadOutput>> {
        let input = req.input;
        let key = self.key(&input.bucket, &input.key)?;
        if input.if_match.is_some() || input.if_none_match.is_some() {
            return Err(s3_error!(NotImplemented));
        }
        let parts = input.multipart_upload.and_then(|upload| upload.parts);
        let parts = parts.unwrap_or_default().into_iter().map(|part| {
            let (Some(number), Some(etag)) = (part.part_number, part.e_tag) else {
                return Err(s3_error!(MalformedXML, "a part needs a number and an ETag"));
            };
            Ok((part_number(number)?, etag.into_value()))
        });
        let parts = parts.collect::<S3Result<Vec<_>>>()?;
        let tag = self.objects.finish_upload(key, input.upload_id, parts);
        Ok(S3Response::new(CompleteMultipartUploadOutput {
            e_tag: Some(etag(tag.await?)),
            bucket: Some(input.bucket),
            key: Some(input.key),
            ..CompleteMultipartUploadOutput::default()
        }))
    }

    async fn abort_multipart_upload(
        &self,
        req: S3Request<AbortMultipartUploadInput>,
    ) -> S3Result<S3Response<AbortMultipartUploadOutput>> {
        let key = self.key(&req.input.bucket, &req.input.key)?;
        self.objects.abort_upload(key, req.input.upload_id).await?;
        Ok(S3Response::new(AbortMultipartUploadOutput::default()))
    }

    async fn list_objects_v2(
        &self,
        req: S3Request<ListObjectsV2Input>,
    ) -> S3Result<S3Response<ListObjectsV2Output>> {
        let input = req.input;
        self.buckets.check_exists(&input.bucket)?;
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
        let page = self.objects.list(&input.bucket, prefix, &after, max);

        // An empty page has no key to continue from.
        let last = page.entries.last().filter(|_| page.truncated);
        let next = last.map(|entry| token(&entry.key));
        let contents = page.entries.into_iter().map(|entry| Object {
            key: Some(entry.key),
            size: i64::try_from(entry.size).ok(),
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
