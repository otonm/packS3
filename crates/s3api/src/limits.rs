//! Limits on memory and queue slots (invariant I9).

use bytes::Bytes;
use s3s::{S3Result, s3_error};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A number of units that requests share. Waiting requests are served in order.
pub(crate) struct Budget {
    free: Arc<Semaphore>,
    total: usize,
}

impl Budget {
    pub(crate) fn new(total: usize) -> Self {
        let total = total.clamp(1, Semaphore::MAX_PERMITS);
        Self {
            free: Arc::new(Semaphore::new(total)),
            total,
        }
    }

    /// Waits for `units`. A request for more than there are takes all of them and runs alone.
    pub(crate) async fn reserve(&self, units: usize) -> S3Result<OwnedSemaphorePermit> {
        let units = u32::try_from(units.min(self.total)).unwrap_or(u32::MAX);
        let permit = Arc::clone(&self.free).acquire_many_owned(units).await;
        permit.map_err(|_| s3_error!(ServiceUnavailable))
    }
}

struct Held<T> {
    data: T,
    _permit: OwnedSemaphorePermit,
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for Held<T> {
    fn as_ref(&self) -> &[u8] {
        self.data.as_ref()
    }
}

/// Keeps the reservation until the last reference to the data is gone.
pub(crate) fn hold<T>(data: T, permit: OwnedSemaphorePermit) -> Bytes
where
    T: AsRef<[u8]> + Send + 'static,
{
    Bytes::from_owner(Held {
        data,
        _permit: permit,
    })
}
