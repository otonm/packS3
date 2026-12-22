//! `Vfs` on a real directory.

use crate::vfs::{Vfs, VfsFile};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// A real directory.
#[derive(Debug)]
pub struct RealFs {
    root: PathBuf,
}

/// An open file on a real filesystem.
#[derive(Debug)]
pub struct RealFile {}

impl RealFs {
    /// Uses `root` as the root of all paths.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }
}

fn stub<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Vfs for RealFs {
    type File = RealFile;
    fn create_new(&self, _: &Path) -> io::Result<RealFile> {
        stub()
    }
    fn open_read(&self, _: &Path) -> io::Result<RealFile> {
        stub()
    }
    fn open_append(&self, _: &Path) -> io::Result<RealFile> {
        stub()
    }
    fn read_dir(&self, _: &Path) -> io::Result<Vec<OsString>> {
        stub()
    }
    fn unlink(&self, _: &Path) -> io::Result<()> {
        stub()
    }
    fn sync_dir(&self, _: &Path) -> io::Result<()> {
        stub()
    }
    fn free_bytes(&self) -> io::Result<u64> {
        stub()
    }
}

impl VfsFile for RealFile {
    fn write_all_vectored_at(&self, _: &[&[u8]], _: u64) -> io::Result<()> {
        stub()
    }
    fn read_exact_at(&self, _: &mut [u8], _: u64) -> io::Result<()> {
        stub()
    }
    fn sync_all(&self) -> io::Result<()> {
        stub()
    }
    fn len(&self) -> io::Result<u64> {
        stub()
    }
    fn try_lock(&self) -> io::Result<bool> {
        stub()
    }
}
