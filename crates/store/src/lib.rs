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
#![allow(dead_code, reason = "used from the next task on")]

mod deletelog;
mod format;
#[doc(hidden)]
pub mod fuzzing;
mod index;
mod key;
mod realfs;
mod scan;
mod vfs;

pub use index::{ListEntry, ListPage};
pub use key::{InvalidKey, MAX_KEY_LEN, ObjectKey};
pub use realfs::{RealFile, RealFs};
pub use vfs::{Vfs, VfsFile};
