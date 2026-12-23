//! Maps errors to S3 error codes. PBS retries 500 and 503, but not 400.

use s3s::stream::upload_stream::UploadStreamError;
use s3s::{BodySizeLimitExceeded, S3Error, S3ErrorCode, StdError};
use store::StoreError;

pub(crate) fn store(error: StoreError) -> S3Error {
    let code = match error {
        StoreError::ReadOnly | StoreError::NoSpace | StoreError::ShuttingDown => {
            S3ErrorCode::ServiceUnavailable
        }
        StoreError::Busy => S3ErrorCode::SlowDown,
        StoreError::TooLarge => S3ErrorCode::EntityTooLarge,
        StoreError::Damaged | StoreError::Io(_) => S3ErrorCode::InternalError,
    };
    if code == S3ErrorCode::InternalError {
        tracing::error!(%error, "a request failed because of damaged data or a disk error");
    }
    S3Error::with_source(code, Box::new(error))
}

/// An error while reading an upload.
pub(crate) fn upload(error: StdError) -> S3Error {
    let code = if let Some(error) = error.downcast_ref::<UploadStreamError>() {
        error.to_s3_error_code()
    } else if error.is::<BodySizeLimitExceeded>() {
        S3ErrorCode::EntityTooLarge
    } else {
        S3ErrorCode::IncompleteBody
    };
    S3Error::with_source(code, error)
}
