//! `Vfs` on a real directory.

use crate::vfs::{Vfs, VfsFile};
use rustix::fs::{AtFlags, CWD, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsString;
use std::io::{self, ErrorKind, IoSlice};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

/// Most buffers Linux accepts in one vectored write.
const IOV_MAX: usize = 1024;

/// A real directory.
#[derive(Debug)]
pub struct RealFs {
    root: PathBuf,
}

/// An open file on a real filesystem.
#[derive(Debug)]
pub struct RealFile {
    fd: OwnedFd,
}

impl RealFs {
    /// Uses `root` as the root of all paths.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    fn open(&self, path: &Path, flags: OFlags) -> io::Result<RealFile> {
        let path = self.root.join(path);
        let mode = Mode::RUSR | Mode::WUSR;
        let fd = retry(|| rustix::fs::openat(CWD, &path, flags | OFlags::CLOEXEC, mode))?;
        Ok(RealFile { fd })
    }
}

fn retry<T>(op: impl FnMut() -> Result<T, Errno>) -> io::Result<T> {
    Ok(rustix::io::retry_on_intr(op)?)
}

fn advance(offset: u64, by: usize) -> io::Result<u64> {
    u64::try_from(by)
        .ok()
        .and_then(|by| offset.checked_add(by))
        .ok_or_else(|| ErrorKind::FileTooLarge.into())
}

impl Vfs for RealFs {
    type File = RealFile;

    fn create_new(&self, path: &Path) -> io::Result<RealFile> {
        self.open(path, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)
    }

    fn open_read(&self, path: &Path) -> io::Result<RealFile> {
        self.open(path, OFlags::RDONLY)
    }

    // Not O_APPEND: on Linux that makes pwrite ignore its offset.
    fn open_append(&self, path: &Path) -> io::Result<RealFile> {
        self.open(path, OFlags::RDWR)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        std::fs::read_dir(self.root.join(path))?
            .map(|entry| Ok(entry?.file_name()))
            .collect()
    }

    fn unlink(&self, path: &Path) -> io::Result<()> {
        let path = self.root.join(path);
        retry(|| rustix::fs::unlinkat(CWD, &path, AtFlags::empty()))
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.open(path, OFlags::RDONLY | OFlags::DIRECTORY)?
            .sync_all()
    }

    fn free_bytes(&self) -> io::Result<u64> {
        let stat = retry(|| rustix::fs::statvfs(&self.root))?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
}

impl VfsFile for RealFile {
    fn write_all_vectored_at(&self, bufs: &[&[u8]], mut offset: u64) -> io::Result<()> {
        let mut slices: Vec<IoSlice<'_>> = bufs.iter().map(|b| IoSlice::new(b)).collect();
        let mut rest = slices.as_mut_slice();
        // Drops leading empty buffers, so that a write of 0 bytes always means failure.
        IoSlice::advance_slices(&mut rest, 0);
        while !rest.is_empty() {
            let chunk = rest.get(..IOV_MAX).unwrap_or(rest);
            let written = retry(|| rustix::io::pwritev(&self.fd, chunk, offset))?;
            if written == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            offset = advance(offset, written)?;
            IoSlice::advance_slices(&mut rest, written);
        }
        Ok(())
    }

    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let read = retry(|| rustix::io::pread(&self.fd, &mut *buf, offset))?;
            if read == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            offset = advance(offset, read)?;
            buf = buf.get_mut(read..).unwrap_or_default();
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        retry(|| rustix::fs::fsync(&self.fd))
    }

    fn len(&self) -> io::Result<u64> {
        let stat = retry(|| rustix::fs::fstat(&self.fd))?;
        u64::try_from(stat.st_size).map_err(|_| ErrorKind::InvalidData.into())
    }

    fn try_lock(&self) -> io::Result<bool> {
        match rustix::fs::flock(&self.fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(true),
            Err(Errno::WOULDBLOCK) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}
