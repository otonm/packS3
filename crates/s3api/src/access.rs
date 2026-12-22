//! Which key opens which bucket.

use s3s::access::{S3Access, S3AccessContext};
use s3s::auth::Credentials;
use s3s::path::S3Path;
use s3s::{S3Result, s3_error};
use std::sync::Arc;

/// Names of the buckets, each with its access key.
#[derive(Clone)]
pub(crate) struct Buckets(pub(crate) Arc<[(String, String)]>);

impl Buckets {
    pub(crate) fn check_exists(&self, bucket: &str) -> S3Result<()> {
        if self.0.iter().any(|(name, _)| name == bucket) {
            Ok(())
        } else {
            Err(s3_error!(NoSuchBucket))
        }
    }

    /// Refuses a bucket that belongs to another key. Unknown buckets are left to the operation.
    pub(crate) fn check_key(
        &self,
        credentials: Option<&Credentials>,
        bucket: &str,
    ) -> S3Result<()> {
        if self.check_exists(bucket).is_ok() && !self.of(credentials).any(|own| own == bucket) {
            return Err(s3_error!(AccessDenied, "this key is for another bucket"));
        }
        Ok(())
    }

    /// The buckets that these credentials open.
    pub(crate) fn of(&self, credentials: Option<&Credentials>) -> impl Iterator<Item = &str> {
        let key = credentials.map(|credentials| credentials.access_key.as_str());
        let own = self.0.iter().filter(move |(_, own)| key == Some(own));
        own.map(|(name, _)| name.as_str())
    }
}

#[async_trait::async_trait]
impl S3Access for Buckets {
    /// Runs before every operation. The source of a copy is checked there.
    async fn check(&self, cx: &mut S3AccessContext<'_>) -> S3Result<()> {
        if cx.credentials().is_none() {
            return Err(s3_error!(AccessDenied, "Signature is required"));
        }
        match cx.s3_path() {
            S3Path::Root => Ok(()),
            S3Path::Bucket { bucket } | S3Path::Object { bucket, .. } => {
                self.check_key(cx.credentials(), bucket)
            }
        }
    }
}
