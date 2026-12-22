//! `RealFs` and `SimFs` must behave the same.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "test code"
)]

use std::io::ErrorKind;
use std::path::Path;
use store::{RealFs, Vfs, VfsFile};
use testkit::SimFs;

fn read(f: &impl VfsFile, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0; len];
    f.read_exact_at(&mut buf, offset).unwrap();
    buf
}

fn create_is_exclusive(fs: &impl Vfs) {
    let p = Path::new("d/a");
    fs.create_new(p).unwrap();
    assert_eq!(
        fs.create_new(p).err().unwrap().kind(),
        ErrorKind::AlreadyExists
    );
}

fn missing_files_are_not_found(fs: &impl Vfs) {
    let p = Path::new("d/none");
    assert_eq!(fs.open_read(p).err().unwrap().kind(), ErrorKind::NotFound);
    assert_eq!(fs.open_append(p).err().unwrap().kind(), ErrorKind::NotFound);
    assert_eq!(fs.unlink(p).unwrap_err().kind(), ErrorKind::NotFound);
}

fn vectored_write_beyond_iov_max(fs: &impl Vfs) {
    let parts: Vec<Vec<u8>> = (0..3000u32)
        .map(|i| i.to_le_bytes()[..usize::try_from(i % 5).unwrap().min(4)].to_vec())
        .collect();
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    let f = fs.create_new(Path::new("d/v")).unwrap();
    assert!(f.is_empty().unwrap());
    f.write_all_vectored_at(&refs, 7).unwrap();
    f.sync_all().unwrap();
    let all = parts.concat();
    let r = fs.open_read(Path::new("d/v")).unwrap();
    assert_eq!(r.len().unwrap(), 7 + all.len() as u64);
    assert_eq!(read(&r, 0, 7), [0; 7]);
    assert_eq!(read(&r, 7, all.len()), all);
}

fn read_past_end_is_eof(fs: &impl Vfs) {
    let f = fs.create_new(Path::new("d/s")).unwrap();
    f.write_all_vectored_at(&[b"abc"], 0).unwrap();
    let r = fs.open_read(Path::new("d/s")).unwrap();
    assert_eq!(
        r.read_exact_at(&mut [0; 4], 0).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert_eq!(
        r.read_exact_at(&mut [0; 1], 9).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}

fn append_keeps_existing_data(fs: &impl Vfs) {
    let p = Path::new("d/app");
    fs.create_new(p)
        .unwrap()
        .write_all_vectored_at(&[b"abc"], 0)
        .unwrap();
    let f = fs.open_append(p).unwrap();
    f.write_all_vectored_at(&[b"de", b"f"], 3).unwrap();
    f.sync_all().unwrap();
    assert_eq!(read(&fs.open_read(p).unwrap(), 0, 6), b"abcdef");
}

fn unlinked_file_stays_readable(fs: &impl Vfs) {
    let p = Path::new("d/u");
    fs.create_new(p)
        .unwrap()
        .write_all_vectored_at(&[b"abc"], 0)
        .unwrap();
    let r = fs.open_read(p).unwrap();
    fs.unlink(p).unwrap();
    fs.sync_dir(Path::new("d")).unwrap();
    assert_eq!(fs.open_read(p).err().unwrap().kind(), ErrorKind::NotFound);
    assert_eq!(read(&r, 0, 3), b"abc");
}

fn lists_one_directory(fs: &impl Vfs) {
    for p in ["d/1", "d/2", "e/3"] {
        fs.create_new(Path::new(p)).unwrap();
    }
    fs.unlink(Path::new("d/1")).unwrap();
    assert_eq!(fs.read_dir(Path::new("d")).unwrap(), ["2"]);
    assert_eq!(
        fs.read_dir(Path::new("nope")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

fn lock_is_exclusive_until_closed(fs: &impl Vfs) {
    let p = Path::new("d/l");
    let a = fs.create_new(p).unwrap();
    let b = fs.open_read(p).unwrap();
    assert!(a.try_lock().unwrap());
    assert!(!b.try_lock().unwrap());
    drop(a);
    assert!(b.try_lock().unwrap());
}

fn reports_free_space(fs: &impl Vfs) {
    assert!(fs.free_bytes().unwrap() > 0);
}

macro_rules! contract {
    ($($name:ident),* $(,)?) => {
        mod real { $(#[test] fn $name() {
            let dir = tempfile::tempdir().unwrap();
            for d in ["d", "e"] { std::fs::create_dir(dir.path().join(d)).unwrap(); }
            super::$name(&super::RealFs::new(dir.path()));
        })* }
        mod sim { $(#[test] fn $name() {
            super::$name(&super::SimFs::new(&["d", "e"], 1));
        })* }
    };
}

contract!(
    create_is_exclusive,
    missing_files_are_not_found,
    vectored_write_beyond_iov_max,
    read_past_end_is_eof,
    append_keeps_existing_data,
    unlinked_file_stays_readable,
    lists_one_directory,
    lock_is_exclusive_until_closed,
    reports_free_space,
);
