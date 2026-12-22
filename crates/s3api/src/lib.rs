//! S3 operations on top of the storage engine.
//!
//! Implements the nine operations that Proxmox Backup Server uses. Everything else is refused.

mod error;
mod limits;
mod ops;

use limits::Budget;
use s3s::auth::{SecretKey, SimpleAuth};
use s3s::config::{S3Config, StaticConfigProvider};
use s3s::region::Region;
use s3s::service::{S3Service, S3ServiceBuilder};
use std::sync::Arc;
use store::{QUEUE_LEN, Store, Vfs};

/// Largest object, in bytes.
const MAX_OBJECT: u64 = 256 << 20;
/// Largest `DeleteObjects` request, in bytes.
const MAX_XML: usize = 2 << 20;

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
    let mut config = S3Config::default();
    config.expected_region = Some(options.region);
    config.sig_v4_allowed_services = vec!["s3".into()];
    config.put_object_max_size = Some(MAX_OBJECT);
    config.xml_max_body_size = MAX_XML;
    // PBS signs headers. Other ways in are not needed. SigV2 is off by default, and the limits
    // for forms, custom routes and chunked signatures belong to features that are not used.
    config.allow_presigned_url = false;
    config.allow_post_signature = false;

    let mut builder = S3ServiceBuilder::new(ops::Api {
        store,
        buckets: options.buckets,
        uploads: Budget::new(options.upload_memory),
        downloads: Budget::new(options.download_memory),
        queue: Budget::new(QUEUE_LEN),
    });
    builder.set_config(Arc::new(StaticConfigProvider::new(Arc::new(config))));
    // With authentication, unsigned requests are refused by default.
    builder.set_auth(SimpleAuth::from_single(
        options.access_key,
        options.secret_key,
    ));
    builder.build()
}
