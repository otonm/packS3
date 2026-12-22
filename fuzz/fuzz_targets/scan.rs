#![no_main]
use std::io;
use store::VfsFile;

struct Bytes<'a>(&'a [u8]);

impl VfsFile for Bytes<'_> {
    fn write_all_vectored_at(&self, _: &[&[u8]], _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let from = usize::try_from(offset).unwrap();
        let found = self
            .0
            .get(from..from + buf.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(found);
        Ok(())
    }
    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn try_lock(&self) -> io::Result<bool> {
        Ok(true)
    }
}

// The scan starts after the header block, so put an empty one in front.
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let segment = [&[0; 4096], data].concat();
    store::fuzzing::scan(&Bytes(&segment));
});
