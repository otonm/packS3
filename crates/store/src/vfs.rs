//! The filesystem operations the engine uses, as traits so tests can inject crashes and faults.

use std::ffi::OsString;
use std::io;
use std::path::Path;

/// A directory tree. All paths are relative to its root.
pub trait Vfs: Send + Sync + 'static {
    /// An open file.
    type File: VfsFile;

    /// Creates a file for writing. Fails if it exists.
    ///
    /// # Errors
    /// Any I/O error; `AlreadyExists` if the name is taken.
    fn create_new(&self, path: &Path) -> io::Result<Self::File>;

    /// Opens a file for reading.
    ///
    /// # Errors
    /// Any I/O error; `NotFound` if the file is absent.
    fn open_read(&self, path: &Path) -> io::Result<Self::File>;

    /// Opens an existing file so that data can be added after its end.
    ///
    /// # Errors
    /// Any I/O error; `NotFound` if the file is absent.
    fn open_append(&self, path: &Path) -> io::Result<Self::File>;

    /// Lists the names in a directory, in no particular order.
    ///
    /// # Errors
    /// Any I/O error.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<OsString>>;

    /// Removes a file. Handles that are already open stay usable.
    ///
    /// # Errors
    /// Any I/O error; `NotFound` if the file is absent.
    fn unlink(&self, path: &Path) -> io::Result<()>;

    /// Makes created and removed names in a directory durable.
    ///
    /// # Errors
    /// Any I/O error.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;

    /// Bytes available to this process.
    ///
    /// # Errors
    /// Any I/O error.
    fn free_bytes(&self) -> io::Result<u64>;
}

/// An open file.
pub trait VfsFile: Send + Sync {
    /// Writes all buffers, one after the other, starting at `offset`.
    ///
    /// # Errors
    /// Any I/O error. Some of the data may have been written.
    fn write_all_vectored_at(&self, bufs: &[&[u8]], offset: u64) -> io::Result<()>;

    /// Fills `buf` from `offset`.
    ///
    /// # Errors
    /// Any I/O error; `UnexpectedEof` if the file is too short.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;

    /// Makes the file's data and length durable.
    ///
    /// # Errors
    /// Any I/O error. The data must then be considered lost.
    fn sync_all(&self) -> io::Result<()>;

    /// Current length in bytes.
    ///
    /// # Errors
    /// Any I/O error.
    fn len(&self) -> io::Result<u64>;

    /// Whether the file is empty.
    ///
    /// # Errors
    /// Any I/O error.
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Takes an exclusive lock, held until the file is closed. Returns false if someone else has it.
    ///
    /// # Errors
    /// Any I/O error.
    fn try_lock(&self) -> io::Result<bool>;
}
