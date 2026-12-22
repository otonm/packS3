//! An in-memory filesystem that keeps apart what a process sees and what is on disk.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use store::{Vfs, VfsFile};

/// Kinds of operation that can be counted or made to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    /// Creating a file.
    Create,
    /// Opening an existing file.
    Open,
    /// Reading data.
    Read,
    /// Writing data.
    Write,
    /// Syncing a file.
    Sync,
    /// Syncing a directory.
    SyncDir,
    /// Removing a file.
    Unlink,
    /// Listing a directory.
    ReadDir,
}

/// The simulated filesystem. Clones share the same state.
#[derive(Debug, Clone)]
pub struct SimFs {}

/// An open file on a [`SimFs`].
#[derive(Debug)]
pub struct SimFile {}

impl SimFs {
    /// An empty filesystem with the given directories. `seed` decides the outcome of faults.
    #[must_use]
    pub fn new(_dirs: &[&str], _seed: u64) -> Self {
        Self {}
    }
    /// What is left after the machine stops now. `seed` decides the fate of unsynced changes.
    #[must_use]
    pub fn crash(&self, _seed: u64) -> Self {
        Self {}
    }
    /// What a new process sees if this one dies now but the kernel keeps running.
    #[must_use]
    pub fn process_crash(&self) -> Self {
        Self {}
    }
    /// Makes the `n`th operation of this kind from now fail, counting from 1.
    pub fn fail_nth(&self, _op: OpKind, _n: u64, _errno: i32) {}
    /// Makes every operation of this kind fail from now on.
    pub fn fail_always(&self, _op: OpKind, _errno: i32) {}
    /// Lets `n` more changing operations happen, then fails everything, as if the process had stopped.
    pub fn stop_after(&self, _n: u64) {}
    /// Number of operations of this kind so far.
    #[must_use]
    pub fn count(&self, _op: OpKind) -> u64 {
        u64::MAX
    }
    /// Number of operations of any kind so far.
    #[must_use]
    pub fn total_ops(&self) -> u64 {
        u64::MAX
    }
    /// Number of writes to blocks that had already been synced (invariant I3).
    #[must_use]
    pub fn rewritten_blocks(&self) -> u64 {
        u64::MAX
    }
    /// Sets the value `free_bytes` reports.
    pub fn set_free_bytes(&self, _free: u64) {}
}

fn stub<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Vfs for SimFs {
    type File = SimFile;
    fn create_new(&self, _: &Path) -> io::Result<SimFile> {
        stub()
    }
    fn open_read(&self, _: &Path) -> io::Result<SimFile> {
        stub()
    }
    fn open_append(&self, _: &Path) -> io::Result<SimFile> {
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

impl VfsFile for SimFile {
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
