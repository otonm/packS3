//! Storage engine: packs objects into large append-only segment files.
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "test code"
    )
)]

mod commit;
mod compact;
mod deletelog;
mod error;
mod format;
mod fsck;
#[doc(hidden)]
pub mod fuzzing;
mod index;
mod key;
mod read;
mod realfs;
mod recovery;
mod scan;
mod segment;
mod store;
mod vfs;

pub use commit::{Engine, Op, Options, PutMode, PutOutcome, Reply};
pub use error::{OpenError, StoreError};
pub use fsck::{Finding, fsck};
pub use index::{ListEntry, ListPage};
pub use key::{InvalidKey, MAX_KEY_LEN, ObjectKey};
pub use read::{Object, ObjectInfo, Reader, Stats};
pub use realfs::{RealFile, RealFs};
pub use recovery::create_store;
pub use store::{QUEUE_LEN, Store};
pub use vfs::{Vfs, VfsFile};
