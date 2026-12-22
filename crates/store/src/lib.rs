//! Storage engine: packs objects into large append-only segment files.

mod realfs;
mod vfs;

pub use realfs::{RealFile, RealFs};
pub use vfs::{Vfs, VfsFile};
