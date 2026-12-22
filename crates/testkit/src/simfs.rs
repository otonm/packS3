//! An in-memory filesystem that keeps apart what a process sees and what is on disk.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test support: a panic is an acceptable outcome"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use store::{Vfs, VfsFile};

const BLOCK: usize = 4096;
const SECTOR: usize = 512;

/// Kinds of operation that can be counted or made to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

impl OpKind {
    fn changes_disk(self) -> bool {
        !matches!(self, Self::Open | Self::Read | Self::ReadDir)
    }
}

/// The simulated filesystem. Clones share the same state.
#[derive(Debug, Clone)]
pub struct SimFs {
    state: Arc<Mutex<State>>,
}

/// An open file on a [`SimFs`].
#[derive(Debug)]
pub struct SimFile {
    state: Arc<Mutex<State>>,
    inode: usize,
    locked: Mutex<bool>,
}

#[derive(Debug, Default)]
struct Gate {
    held: bool,
    waiting: u32,
}

type SharedGate = Arc<(Mutex<Gate>, Condvar)>;

/// Keeps file syncs waiting until dropped. See [`SimFs::hold_syncs`].
#[derive(Debug)]
pub struct SyncHold(SharedGate);

impl SyncHold {
    /// Blocks until a sync is waiting.
    pub fn wait_for_sync(&self) {
        let gate = lock(&self.0.0);
        drop(self.0.1.wait_while(gate, |gate| gate.waiting == 0));
    }
}

impl Drop for SyncHold {
    fn drop(&mut self) {
        lock(&self.0.0).held = false;
        self.0.1.notify_all();
    }
}

#[derive(Debug, Clone, Default)]
struct Inode {
    /// What processes read.
    cache: Vec<u8>,
    /// What a machine crash cannot take away.
    disk: Vec<u8>,
    /// Blocks that differ and will be written by the next sync.
    dirty: BTreeSet<usize>,
    /// Blocks that have been part of a successful sync.
    synced: BTreeSet<usize>,
    /// Blocks on broken sectors.
    unreadable: BTreeSet<usize>,
    locked: bool,
}

#[derive(Debug, Clone)]
struct Fault {
    op: OpKind,
    /// Operations to let through first.
    skip: u64,
    once: bool,
    errno: i32,
}

#[derive(Debug, Clone)]
struct State {
    dirs: BTreeSet<PathBuf>,
    inodes: Vec<Inode>,
    /// Names as processes see them, and as they are on disk.
    names: BTreeMap<PathBuf, usize>,
    disk_names: BTreeMap<PathBuf, usize>,
    faults: Vec<Fault>,
    stop_after: Option<u64>,
    counts: HashMap<OpKind, u64>,
    rewritten: u64,
    free: u64,
    gate: SharedGate,
    rng: Rng,
}

/// `SplitMix64`. Small, seedable, good enough to pick outcomes.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        usize::try_from(z % u64::try_from(n).unwrap_or(1)).unwrap_or(0)
    }

    fn coin(&mut self) -> bool {
        self.below(2) == 0
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn to_usize(n: u64) -> io::Result<usize> {
    usize::try_from(n).map_err(|_| ErrorKind::FileTooLarge.into())
}

/// Copies `range` of `from` into `to`, growing `to` as needed.
fn copy_range(from: &[u8], to: &mut Vec<u8>, range: Range<usize>) {
    let end = range.end.min(from.len());
    if range.start >= end {
        return;
    }
    if to.len() < end {
        to.resize(end, 0);
    }
    to[range.start..end].copy_from_slice(&from[range.start..end]);
}

fn block_range(block: usize) -> Range<usize> {
    block * BLOCK..(block + 1) * BLOCK
}

impl Inode {
    /// The content after a machine crash.
    fn after_crash(&self, rng: &mut Rng) -> Vec<u8> {
        let mut out = self.disk.clone();
        for &block in &self.dirty {
            let whole = block_range(block);
            match rng.below(4) {
                0 | 1 => copy_range(&self.cache, &mut out, whole),
                2 => {}
                _ => {
                    let cut = whole.start + SECTOR * (1 + rng.below(BLOCK / SECTOR - 1));
                    let part = if rng.coin() {
                        whole.start..cut
                    } else {
                        cut..whole.end
                    };
                    copy_range(&self.cache, &mut out, part);
                }
            }
        }
        // The new length can reach the disk without the data, which then reads as zeros.
        if out.len() < self.cache.len() && rng.coin() {
            out.resize(self.cache.len(), 0);
        }
        out
    }
}

impl State {
    fn begin(&mut self, op: OpKind) -> io::Result<()> {
        *self.counts.entry(op).or_default() += 1;
        if let Some(left) = &mut self.stop_after {
            if *left == 0 {
                return Err(io::Error::other("simulated stop"));
            }
            *left -= u64::from(op.changes_disk());
        }
        let mut hit = None;
        self.faults.retain_mut(|fault| {
            if fault.op != op {
                return true;
            }
            if fault.skip > 0 {
                fault.skip -= 1;
                return true;
            }
            hit = hit.or(Some(fault.errno));
            !fault.once
        });
        hit.map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
    }

    fn check_dir(&self, path: &Path) -> io::Result<()> {
        if self.dirs.contains(path) {
            Ok(())
        } else {
            Err(ErrorKind::NotFound.into())
        }
    }

    fn write(&mut self, inode: usize, data: &[u8], offset: usize) {
        if data.is_empty() {
            return;
        }
        let end = offset + data.len();
        let file = &mut self.inodes[inode];
        let blocks = offset / BLOCK..=(end - 1) / BLOCK;
        self.rewritten +=
            u64::try_from(file.synced.range(blocks.clone()).count()).unwrap_or(u64::MAX);
        file.dirty.extend(blocks);
        if file.cache.len() < end {
            file.cache.resize(end, 0);
        }
        file.cache[offset..end].copy_from_slice(data);
    }
}

impl SimFs {
    /// An empty filesystem with the given directories. `seed` decides the outcome of faults.
    #[must_use]
    pub fn new(dirs: &[&str], seed: u64) -> Self {
        Self::from_state(State {
            dirs: dirs.iter().map(PathBuf::from).collect(),
            inodes: Vec::new(),
            names: BTreeMap::new(),
            disk_names: BTreeMap::new(),
            faults: Vec::new(),
            stop_after: None,
            counts: HashMap::new(),
            rewritten: 0,
            free: 1 << 40,
            gate: SharedGate::default(),
            rng: Rng(seed),
        })
    }

    fn from_state(state: State) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    /// What is left after the machine stops now. `seed` decides the fate of unsynced changes.
    #[must_use]
    pub fn crash(&self, seed: u64) -> Self {
        let old = lock(&self.state);
        let mut rng = Rng(seed);
        let mut names = BTreeMap::new();
        let all: BTreeSet<&PathBuf> = old.names.keys().chain(old.disk_names.keys()).collect();
        for path in all {
            let (visible, disk) = (old.names.get(path), old.disk_names.get(path));
            let survivor = if visible == disk || rng.coin() {
                disk
            } else {
                visible
            };
            if let Some(inode) = survivor {
                names.insert(path.clone(), *inode);
            }
        }
        let inodes = old
            .inodes
            .iter()
            .map(|inode| {
                let disk = inode.after_crash(&mut rng);
                Inode {
                    cache: disk.clone(),
                    // Whatever is on disk now has to be left alone from here on.
                    synced: (0..disk.len().div_ceil(BLOCK)).collect(),
                    unreadable: inode.unreadable.clone(),
                    disk,
                    ..Inode::default()
                }
            })
            .collect();
        Self::from_state(State {
            dirs: old.dirs.clone(),
            inodes,
            disk_names: names.clone(),
            names,
            faults: Vec::new(),
            stop_after: None,
            counts: HashMap::new(),
            rewritten: 0,
            free: old.free,
            gate: SharedGate::default(),
            rng,
        })
    }

    /// What a new process sees if this one dies now but the kernel keeps running.
    #[must_use]
    pub fn process_crash(&self) -> Self {
        let mut state = lock(&self.state).clone();
        for inode in &mut state.inodes {
            inode.locked = false;
        }
        state.faults.clear();
        state.stop_after = None;
        state.counts.clear();
        state.rewritten = 0;
        state.gate = SharedGate::default();
        Self::from_state(state)
    }

    /// Makes the `n`th operation of this kind from now fail, counting from 1.
    pub fn fail_nth(&self, op: OpKind, n: u64, errno: i32) {
        lock(&self.state).faults.push(Fault {
            op,
            skip: n.saturating_sub(1),
            once: true,
            errno,
        });
    }

    /// Makes every operation of this kind fail from now on.
    pub fn fail_always(&self, op: OpKind, errno: i32) {
        lock(&self.state).faults.push(Fault {
            op,
            skip: 0,
            once: false,
            errno,
        });
    }

    /// Lets `n` more changing operations happen, then fails everything, as if the process had
    /// stopped.
    pub fn stop_after(&self, n: u64) {
        lock(&self.state).stop_after = Some(n);
    }

    /// Whether the disk still answers. See [`Self::stop_after`].
    #[must_use]
    pub fn is_running(&self) -> bool {
        lock(&self.state).stop_after != Some(0)
    }

    /// Number of operations of this kind so far.
    #[must_use]
    pub fn count(&self, op: OpKind) -> u64 {
        lock(&self.state).counts.get(&op).copied().unwrap_or(0)
    }

    /// Number of operations of any kind so far.
    #[must_use]
    pub fn total_ops(&self) -> u64 {
        lock(&self.state).counts.values().sum()
    }

    /// Number of operations so far that change the disk, as counted by [`Self::stop_after`].
    #[must_use]
    pub fn changes(&self) -> u64 {
        let state = lock(&self.state);
        let changes = state.counts.iter().filter(|(op, _)| op.changes_disk());
        changes.map(|(_, count)| count).sum()
    }

    /// Number of writes to blocks that had already been synced (invariant I3).
    #[must_use]
    pub fn rewritten_blocks(&self) -> u64 {
        lock(&self.state).rewritten
    }

    /// Damages one byte on disk.
    pub fn damage(&self, path: &str, offset: usize) {
        let mut state = lock(&self.state);
        let inode = state.names[Path::new(path)];
        let file = &mut state.inodes[inode];
        file.cache[offset] ^= 1;
        file.disk[offset] ^= 1;
    }

    /// Makes one 4 KiB block of a file fail every read, also after crashes.
    pub fn break_sector(&self, path: &str, block: usize) {
        let mut state = lock(&self.state);
        let inode = state.names[Path::new(path)];
        state.inodes[inode].unreadable.insert(block);
    }

    /// Names in a directory as processes see them, without counting as an operation.
    #[must_use]
    pub fn names(&self, dir: &str) -> Vec<String> {
        let state = lock(&self.state);
        let inside = state
            .names
            .keys()
            .filter(|p| p.parent() == Some(Path::new(dir)));
        let name = |p: &PathBuf| Some(p.file_name()?.to_str()?.to_owned());
        inside.filter_map(name).collect()
    }

    /// Makes file syncs wait until the returned guard is dropped.
    #[must_use]
    pub fn hold_syncs(&self) -> SyncHold {
        let gate = Arc::clone(&lock(&self.state).gate);
        lock(&gate.0).held = true;
        SyncHold(gate)
    }

    /// Sets the value `free_bytes` reports.
    pub fn set_free_bytes(&self, free: u64) {
        lock(&self.state).free = free;
    }

    fn file(&self, inode: usize) -> SimFile {
        SimFile {
            state: Arc::clone(&self.state),
            inode,
            locked: Mutex::new(false),
        }
    }
}

impl Vfs for SimFs {
    type File = SimFile;

    fn create_new(&self, path: &Path) -> io::Result<SimFile> {
        let mut state = lock(&self.state);
        state.begin(OpKind::Create)?;
        state.check_dir(path.parent().unwrap_or(Path::new("")))?;
        if state.names.contains_key(path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let inode = state.inodes.len();
        state.inodes.push(Inode::default());
        state.names.insert(path.to_owned(), inode);
        Ok(self.file(inode))
    }

    fn open_read(&self, path: &Path) -> io::Result<SimFile> {
        let mut state = lock(&self.state);
        state.begin(OpKind::Open)?;
        let inode = *state.names.get(path).ok_or(ErrorKind::NotFound)?;
        Ok(self.file(inode))
    }

    fn open_append(&self, path: &Path) -> io::Result<SimFile> {
        self.open_read(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let mut state = lock(&self.state);
        state.begin(OpKind::ReadDir)?;
        state.check_dir(path)?;
        let inside = state.names.keys().filter(|p| p.parent() == Some(path));
        Ok(inside
            .filter_map(|p| p.file_name())
            .map(OsString::from)
            .collect())
    }

    fn unlink(&self, path: &Path) -> io::Result<()> {
        let mut state = lock(&self.state);
        state.begin(OpKind::Unlink)?;
        state.names.remove(path).ok_or(ErrorKind::NotFound)?;
        Ok(())
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let mut state = lock(&self.state);
        state.begin(OpKind::SyncDir)?;
        state.check_dir(path)?;
        let State {
            names, disk_names, ..
        } = &mut *state;
        disk_names.retain(|p, _| p.parent() != Some(path));
        let inside = names.iter().filter(|(p, _)| p.parent() == Some(path));
        disk_names.extend(inside.map(|(p, inode)| (p.clone(), *inode)));
        Ok(())
    }

    fn free_bytes(&self) -> io::Result<u64> {
        Ok(lock(&self.state).free)
    }
}

impl VfsFile for SimFile {
    fn write_all_vectored_at(&self, bufs: &[&[u8]], offset: u64) -> io::Result<()> {
        let data = bufs.concat();
        let offset = to_usize(offset)?;
        let mut state = lock(&self.state);
        let result = state.begin(OpKind::Write);
        let len = if result.is_ok() {
            data.len()
        } else if state.stop_after == Some(0) {
            0
        } else {
            // A failed write may have written any part of the data.
            state.rng.below(data.len() + 1)
        };
        state.write(self.inode, &data[..len], offset);
        result
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let offset = to_usize(offset)?;
        let mut state = lock(&self.state);
        state.begin(OpKind::Read)?;
        let Inode {
            cache, unreadable, ..
        } = &state.inodes[self.inode];
        let end = offset.saturating_add(buf.len());
        if unreadable
            .range(offset / BLOCK..end.div_ceil(BLOCK))
            .next()
            .is_some()
        {
            return Err(io::Error::from_raw_os_error(5));
        }
        buf.copy_from_slice(cache.get(offset..end).ok_or(ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        let gate = Arc::clone(&lock(&self.state).gate);
        let mut waiting = lock(&gate.0);
        if waiting.held {
            waiting.waiting += 1;
            gate.1.notify_all();
            drop(gate.1.wait_while(waiting, |gate| gate.held));
        } else {
            drop(waiting);
        }
        let mut state = lock(&self.state);
        let result = state.begin(OpKind::Sync);
        if result.is_err() && state.stop_after == Some(0) {
            return result;
        }
        let State { inodes, rng, .. } = &mut *state;
        let file = &mut inodes[self.inode];
        for block in std::mem::take(&mut file.dirty) {
            // After a failed sync the kernel forgets the blocks it could not write.
            if result.is_ok() || rng.coin() {
                copy_range(&file.cache, &mut file.disk, block_range(block));
            }
            if result.is_ok() {
                file.synced.insert(block);
            }
        }
        if result.is_ok() {
            file.disk.resize(file.cache.len(), 0);
        }
        result
    }

    fn len(&self) -> io::Result<u64> {
        let state = lock(&self.state);
        u64::try_from(state.inodes[self.inode].cache.len()).map_err(io::Error::other)
    }

    fn try_lock(&self) -> io::Result<bool> {
        let mut mine = lock(&self.locked);
        let mut state = lock(&self.state);
        let held = &mut state.inodes[self.inode].locked;
        if *held && !*mine {
            return Ok(false);
        }
        *held = true;
        *mine = true;
        Ok(true)
    }
}

impl Drop for SimFile {
    fn drop(&mut self) {
        if *lock(&self.locked) {
            lock(&self.state).inodes[self.inode].locked = false;
        }
    }
}
