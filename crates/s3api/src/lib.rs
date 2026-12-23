//! S3 operations on top of the storage engine.
//!
//! Implements the operations that Proxmox Backup Server uses, and uploads in parts for Home
//! Assistant. Everything else is refused.

mod access;
mod error;
mod large;
mod limits;
mod ops;

pub use large::Objects;

use access::Buckets;
use limits::Budget;
use s3s::auth::{SecretKey, SimpleAuth};
use s3s::config::{S3Config, StaticConfigProvider};
use s3s::region::Region;
use s3s::service::{S3Service, S3ServiceBuilder};
use std::sync::Arc;
use store::{QUEUE_LEN, Store, Vfs};

/// Largest object or part, in bytes.
const MAX_OBJECT: u64 = 256 << 20;
/// Largest `DeleteObjects` request, in bytes.
const MAX_XML: usize = 2 << 20;
/// Largest signed chunk of an upload, in bytes.
const MAX_SIGNED_CHUNK: usize = 1 << 20;

/// A bucket and the key that opens it.
#[derive(Clone)]
pub struct Bucket {
    /// Its name.
    pub name: String,
    /// Access key.
    pub access_key: String,
    /// Secret key.
    pub secret_key: SecretKey,
}

/// Settings of the S3 service.
#[derive(Clone)]
pub struct Options {
    /// The only region accepted in signatures.
    pub region: Region,
    /// Buckets that exist.
    pub buckets: Vec<Bucket>,
    /// Most memory for uploads, in bytes.
    pub upload_memory: usize,
    /// Most memory for downloads and copies, in bytes.
    pub download_memory: usize,
}

/// Builds the service. Reads the lists of large objects from the disk.
#[must_use]
pub fn service<V: Vfs>(store: Arc<Store<V>>, options: Options) -> (S3Service, Arc<Objects<V>>) {
    let mut config = S3Config::default();
    config.expected_region = Some(options.region);
    config.sig_v4_allowed_services = vec!["s3".into()];
    config.put_object_max_size = Some(MAX_OBJECT);
    config.xml_max_body_size = MAX_XML;
    // Signed chunks are held in memory until their signature is checked, in addition to
    // `upload_memory`.
    config.aws_chunked_stream_max_chunk_size = MAX_SIGNED_CHUNK;
    // PBS signs headers. Other ways in are not needed. SigV2 is off by default, and the limits
    // for forms and custom routes belong to features that are not used.
    config.allow_presigned_url = false;
    config.allow_post_signature = false;

    let mut auth = SimpleAuth::new();
    for bucket in &options.buckets {
        auth.register(bucket.access_key.clone(), bucket.secret_key.clone());
    }
    let buckets = options.buckets.into_iter();
    let buckets = Buckets(buckets.map(|b| (b.name, b.access_key)).collect());
    let downloads = Budget::new(options.download_memory);
    let objects = Arc::new(Objects::new(store, downloads, Budget::new(QUEUE_LEN)));
    let mut builder = S3ServiceBuilder::new(ops::Api {
        objects: Arc::clone(&objects),
        buckets: buckets.clone(),
        uploads: Budget::new(options.upload_memory),
    });
    builder.set_config(Arc::new(StaticConfigProvider::new(Arc::new(config))));
    // With authentication, unsigned requests are refused by default.
    builder.set_auth(auth);
    builder.set_access(buckets);
    (builder.build(), objects)
}
