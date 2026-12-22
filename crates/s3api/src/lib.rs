//! S3 operations on top of the storage engine.

mod ops;

use s3s::auth::SecretKey;
use s3s::region::Region;
use s3s::service::{S3Service, S3ServiceBuilder};
use std::sync::Arc;
use store::{Store, Vfs};

/// Settings of the S3 service.
#[derive(Clone)]
pub struct Options {
    /// The only region accepted in signatures.
    pub region: Region,
    /// Buckets that exist.
    pub buckets: Vec<String>,
    /// Access key of the only user.
    pub access_key: String,
    /// Secret key of the only user.
    pub secret_key: SecretKey,
    /// Most memory for uploads, in bytes.
    pub upload_memory: usize,
    /// Most memory for downloads and copies, in bytes.
    pub download_memory: usize,
}

/// Builds the service.
#[must_use]
pub fn service<V: Vfs>(store: Arc<Store<V>>, options: Options) -> S3Service {
    let _ = (store, options);
    S3ServiceBuilder::new(ops::Api).build()
}
