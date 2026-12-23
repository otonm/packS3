//! The only code that changes a store.

use crate::compact::Compaction;
use crate::deletelog::{self, Entry, LogFile, encode_blocks};
use crate::error::StoreError;
use crate::format::{BLOCK, Kind, MAX_PAYLOAD, Record, Seed, SegmentHeader, align};
use crate::index::{Loc, etag};
use crate::key::ObjectKey;
use crate::read::{Reader, Shared};
use crate::segment::{self, BLOCK_U64, ZEROS};
use crate::vfs::{Vfs, VfsFile};
use bytes::Bytes;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Failed batches in a row after which the store becomes read-only.
const MAX_FAILED_BATCHES: u32 = 3;

/// Limits. The defaults are right for real use; tests use smaller ones.
#[derive(Debug, Clone)]
pub struct Options {
    /// A new segment is started before one exceeds this size.
    pub segment_bytes: u64,
    /// A new segment is started before one exceeds this number of records.
    pub segment_records: usize,
    /// The delete log is rewritten when it exceeds this size.
    pub log_bytes: u64,
    /// Threads that read segments at startup.
    pub load_threads: usize,
    /// Start although segments or the delete log are missing. The missing segments are given up
    /// for good: if their disk comes back later, the files are removed.
    pub accept_missing: bool,
    /// Whether [`crate::Store`] compacts by itself.
    pub compaction: bool,
    /// How long there must be no changes before compaction goes on.
    pub compaction_idle: Duration,
    /// Bytes per second that compaction copies at most.
    pub compaction_rate: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            segment_bytes: 1 << 30,
            segment_records: 65_536,
            log_bytes: 64 << 20,
            load_threads: 8,
            accept_missing: false,
            compaction: true,
            compaction_idle: Duration::from_mins(1),
            compaction_rate: 40 << 20,
        }
    }
}

/// Called once with the outcome of an operation.
pub type Reply<T> = Box<dyn FnOnce(Result<T, StoreError>) + Send>;

/// What to do if the key exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutMode {
    /// Replace the object.
    Replace,
    /// Keep the object and report [`PutOutcome::AlreadyExists`].
    IfAbsent,
}

/// Outcome of a successful upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    /// The object is durable.
    Stored {
        /// Its entity tag, without quotes.
        etag: String,
        /// Its modification time, Unix seconds.
        mtime: u32,
    },
    /// A durable object with this key exists.
    AlreadyExists,
}

/// A change to the store.
pub enum Op {
    /// Store an object.
    Put {
        /// Its key.
        key: ObjectKey,
        /// Its content.
        body: Bytes,
        /// What to do if it exists.
        mode: PutMode,
        /// Receives the outcome.
        reply: Reply<PutOutcome>,
    },
    /// Remove objects. Keys that do not exist are fine.
    Delete {
        /// Their keys.
        keys: Vec<ObjectKey>,
        /// Receives the outcome.
        reply: Reply<()>,
    },
}

impl std::fmt::Debug for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Put {
                key, body, mode, ..
            } => {
                write!(f, "Put({key:?}, {} bytes, {mode:?})", body.len())
            }
            Self::Delete { keys, .. } => write!(f, "Delete({keys:?})"),
        }
    }
}

/// What the committer knows about a segment.
#[derive(Debug, Default)]
pub(crate) struct Segment {
    /// Never written again.
    pub(crate) closed: bool,
    /// See [`segment::Loaded::incomplete`].
    pub(crate) incomplete: bool,
    pub(crate) size: u64,
    /// Size of all its records.
    pub(crate) record_bytes: u64,
    pub(crate) live_records: u64,
    pub(crate) live_bytes: u64,
    /// Offsets of dead records.
    pub(crate) dead: Vec<u32>,
}

/// The segment that records are added to.
pub(crate) struct Active<F> {
    pub(crate) id: u64,
    pub(crate) file: F,
    pub(crate) seed: Seed,
    pub(crate) end: u64,
    pub(crate) batch: u32,
    pub(crate) records: Vec<Record>,
}

/// A record to write.
#[derive(Debug)]
pub(crate) struct Write {
    pub(crate) key: ObjectKey,
    pub(crate) body: Bytes,
    pub(crate) crc: u32,
    pub(crate) mtime: u32,
}

/// A record that dies.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Dead {
    At {
        segment: u64,
        offset: u32,
        bytes: u64,
    },
    /// Written earlier in the same batch.
    Write(usize),
}

/// The combined effect of a batch.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub(crate) writes: Vec<Write>,
    pub(crate) dead: Vec<Dead>,
    /// The last change to each key: a write, or its removal.
    pub(crate) changes: HashMap<ObjectKey, Option<usize>>,
    /// Whether new objects are refused. See [`Engine::is_low_on_space`].
    pub(crate) low_on_space: bool,
}

/// Size of a record on disk, without the padding between batches.
pub(crate) fn record_bytes(key: &ObjectKey, payload_len: u32) -> u64 {
    let record = Record {
        key: key.clone(),
        offset: 0,
        payload_len,
        mtime: 0,
        payload_crc: 0,
    };
    align(record.end(), 8)
}

pub(crate) fn dead_at(key: &ObjectKey, loc: Loc) -> Dead {
    Dead::At {
        segment: loc.segment.into(),
        offset: loc.offset,
        bytes: record_bytes(key, loc.len),
    }
}

pub(crate) fn unix_time() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// A store, driven directly. [`crate::Store`] runs one on its own thread.
pub struct Engine<V: Vfs> {
    pub(crate) shared: Arc<Shared<V>>,
    pub(crate) options: Options,
    active: Option<Active<V::File>>,
    pub(crate) segments: BTreeMap<u64, Segment>,
    pub(crate) retired: BTreeSet<u64>,
    /// Retired segments whose files still exist.
    pub(crate) unlinks: Vec<u64>,
    /// Every id from here on has never been used.
    pub(crate) next_id: u64,
    log: Option<LogFile<V::File>>,
    /// Older generations that still exist.
    pub(crate) old_logs: Vec<u64>,
    pub(crate) next_generation: u64,
    pub(crate) log_sequence: u64,
    rotate_at: u64,
    failed_batches: u32,
    low_on_space: bool,
    pub(crate) compaction: Option<Compaction<V::File>>,
    /// See [`Self::wants_compaction`].
    pub(crate) may_compact: bool,
    /// Holds the lock on the store.
    _identity: V::File,
}

impl<V: Vfs> Engine<V> {
    pub(crate) fn empty(shared: Arc<Shared<V>>, options: Options, identity: V::File) -> Self {
        Self {
            shared,
            rotate_at: options.log_bytes,
            options,
            active: None,
            segments: BTreeMap::new(),
            retired: BTreeSet::new(),
            unlinks: Vec::new(),
            next_id: 1,
            log: None,
            old_logs: Vec::new(),
            next_generation: 1,
            log_sequence: 0,
            failed_batches: 0,
            low_on_space: false,
            compaction: None,
            may_compact: true,
            _identity: identity,
        }
    }

    /// Read access.
    #[must_use]
    pub fn reader(&self) -> Reader<V> {
        Reader {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Applies operations strictly in order, with one sync for all of them, then replies.
    pub fn apply_batch(&mut self, ops: Vec<Op>) {
        let start = Instant::now();
        let count = u64::try_from(ops.len()).unwrap_or(0);
        let has_puts = ops.iter().any(|op| matches!(op, Op::Put { .. }));
        let mut plan = Plan {
            low_on_space: has_puts && self.is_low_on_space(),
            ..Plan::default()
        };
        let mut replies: Vec<Reply<()>> = Vec::new();
        let mtime = u32::try_from(unix_time()).unwrap_or(u32::MAX);
        for op in ops {
            match op {
                Op::Put {
                    key,
                    body,
                    mode,
                    reply,
                } => match self.plan_put(&mut plan, key, body, mode, mtime) {
                    Ok(outcome) => {
                        replies.push(Box::new(move |result| reply(result.map(|()| outcome))));
                    }
                    Err(error) => reply(Err(error)),
                },
                Op::Delete { keys, reply } => {
                    for key in keys {
                        if self.plan_removal(&mut plan, &key) {
                            plan.changes.insert(key, None);
                        }
                    }
                    replies.push(reply);
                }
            }
        }
        let result = if self.shared.is_read_only() {
            Err(StoreError::ReadOnly)
        } else {
            self.execute(&plan).map_err(StoreError::from)
        };
        for reply in replies {
            reply(result.clone());
        }
        self.maintain();
        {
            let mut stats = self.shared.stats.lock();
            stats.batches = stats.batches.saturating_add(1);
            stats.operations = stats.operations.saturating_add(count);
            stats.commit_time = stats.commit_time.saturating_add(start.elapsed());
        }
        self.count_segments();
        self.may_compact = true;
    }

    /// Whether the rest of the space has to be kept for the delete log and for compaction, which
    /// needs two segments. On a full disk, nothing could be deleted to make room again.
    fn is_low_on_space(&mut self) -> bool {
        let reserve = self.options.segment_bytes.saturating_mul(3);
        // If the filesystem does not tell, writing will show whether there is space.
        let free = self.shared.vfs.free_bytes().unwrap_or(u64::MAX);
        let low = free < reserve;
        if low != self.low_on_space {
            self.low_on_space = low;
            if low {
                let (free_mib, needed_mib) = (free >> 20, reserve >> 20);
                tracing::error!(
                    free_mib,
                    needed_mib,
                    "not enough free space, refusing uploads until there is more: restores and deleting still work"
                );
            } else {
                tracing::info!(
                    free_mib = free >> 20,
                    "enough free space again, accepting uploads"
                );
            }
        }
        low
    }

    /// Updates the numbers about segments.
    pub(crate) fn count_segments(&self) {
        let mut stats = self.shared.stats.lock();
        stats.segments = u64::try_from(self.segments.len()).unwrap_or(u64::MAX);
        stats.segment_bytes = self.segments.values().map(|info| info.size).sum();
        stats.live_bytes = self.segments.values().map(|info| info.live_bytes).sum();
    }

    fn plan_put(
        &self,
        plan: &mut Plan,
        key: ObjectKey,
        body: Bytes,
        mode: PutMode,
        mtime: u32,
    ) -> Result<PutOutcome, StoreError> {
        let len = u32::try_from(body.len())
            .ok()
            .filter(|len| *len <= MAX_PAYLOAD);
        let len = len.ok_or(StoreError::TooLarge)?;
        let exists = plan
            .changes
            .get(&key)
            .map_or_else(|| self.shared.index.get(&key).is_some(), Option::is_some);
        if exists && mode == PutMode::IfAbsent {
            return Ok(PutOutcome::AlreadyExists);
        }
        if plan.low_on_space {
            return Err(StoreError::NoSpace);
        }
        self.plan_removal(plan, &key);
        let crc = crc32c::crc32c(&body);
        let etag = etag(&key, len, crc);
        plan.changes.insert(key.clone(), Some(plan.writes.len()));
        plan.writes.push(Write {
            key,
            body,
            crc,
            mtime,
        });
        Ok(PutOutcome::Stored { etag, mtime })
    }

    /// Marks the current version of a key as dead. False if there is none.
    pub(crate) fn plan_removal(&self, plan: &mut Plan, key: &ObjectKey) -> bool {
        let dead = match plan.changes.get(key) {
            Some(change) => change.map(Dead::Write),
            None => self
                .shared
                .index
                .get(key)
                .map(|found| dead_at(key, found.loc)),
        };
        plan.dead.extend(dead);
        dead.is_some()
    }

    /// Makes a plan durable, then visible.
    pub(crate) fn execute(&mut self, plan: &Plan) -> io::Result<()> {
        if plan.writes.is_empty() && plan.dead.is_empty() {
            return Ok(());
        }
        let result = self.execute_changes(plan);
        if result.is_ok() {
            self.failed_batches = 0;
        } else {
            self.failed_batches = self.failed_batches.saturating_add(1);
            if self.failed_batches >= MAX_FAILED_BATCHES {
                self.shared
                    .make_read_only("too many writes failed in a row");
            }
        }
        result
    }

    fn execute_changes(&mut self, plan: &Plan) -> io::Result<()> {
        let locs = self.write_records(&plan.writes)?;
        let written = |i: usize| Some((plan.writes.get(i)?, *locs.get(i)?));
        let dead = plan.dead.iter().filter_map(|dead| match *dead {
            Dead::Write(i) => written(i).map(|(write, loc)| dead_at(&write.key, loc)),
            at @ Dead::At { .. } => Some(at),
        });
        let dead: Vec<Dead> = dead.collect();
        // The new records are durable before the old ones die. After a crash in between, either
        // version is right, because nothing was acknowledged yet.
        self.record_dead(&dead)?;
        for (key, change) in &plan.changes {
            if let Some((write, loc)) = change.and_then(written) {
                self.shared.index.insert(key, loc, write.crc);
            } else {
                self.shared.index.remove(key);
            }
        }
        Ok(())
    }

    /// Writes and syncs records. Returns their positions.
    fn write_records(&mut self, writes: &[Write]) -> io::Result<Vec<Loc>> {
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        match self.try_write_records(writes) {
            // Unraid may place a new file on a disk that still has space.
            Err(e) if e.kind() == io::ErrorKind::StorageFull && !self.shared.is_read_only() => {
                tracing::warn!(
                    "no space left on the disk of this segment, trying a new one, which may be placed on another disk"
                );
                self.try_write_records(writes)
            }
            result => result,
        }
    }

    fn try_write_records(&mut self, writes: &[Write]) -> io::Result<Vec<Loc>> {
        let bytes = writes
            .iter()
            .map(|w| record_bytes(&w.key, len_u32(&w.body)));
        let bytes = align(bytes.sum(), BLOCK_U64);
        let fits = |active: &Active<V::File>| {
            active.end.saturating_add(bytes) <= self.options.segment_bytes
                && active.records.len().saturating_add(writes.len()) <= self.options.segment_records
        };
        let mut active = match self.active.take() {
            Some(active) if fits(&active) => active,
            full => {
                if let Some(full) = full {
                    self.seal(&full);
                }
                let active = self.create_segment(Kind::Normal)?;
                let info = Segment {
                    size: BLOCK_U64,
                    ..Segment::default()
                };
                self.segments.insert(active.id, info);
                active
            }
        };

        let batch = active.batch.saturating_add(1);
        let mut end = active.end;
        let mut records = Vec::with_capacity(writes.len());
        let mut heads = Vec::with_capacity(writes.len());
        for write in writes {
            let record = Record {
                key: write.key.clone(),
                offset: u32::try_from(end).map_err(io::Error::other)?,
                payload_len: len_u32(&write.body),
                mtime: write.mtime,
                payload_crc: write.crc,
            };
            heads.push(record.encode_head(active.seed, batch));
            end = align(record.end(), 8);
            records.push(record);
        }
        let mut bufs: Vec<&[u8]> = Vec::with_capacity(writes.len().saturating_mul(3));
        for ((write, head), record) in writes.iter().zip(&heads).zip(&records) {
            bufs.extend([head, &*write.body, padding(record.end(), 8)]);
        }
        bufs.push(padding(end, BLOCK_U64));
        let segment = u32::try_from(active.id).map_err(io::Error::other)?;

        let written = active.file.write_all_vectored_at(&bufs, active.end);
        let start = Instant::now();
        let written = written.and_then(|()| active.file.sync_all());
        {
            let mut stats = self.shared.stats.lock();
            stats.sync_time = stats.sync_time.saturating_add(start.elapsed());
        }
        if let Err(error) = written {
            tracing::error!(segment = active.id, %error, "writing to this segment failed, nothing more is written to it");
            self.abandon(active.id, &records);
            return Err(error);
        }

        active.end = align(end, BLOCK_U64);
        active.batch = batch;
        if let Some(info) = self.segments.get_mut(&active.id) {
            info.size = active.end;
        }
        let mut locs = Vec::with_capacity(records.len());
        for record in &records {
            self.mark_live(active.id, record_bytes(&record.key, record.payload_len));
            locs.push(Loc {
                segment,
                offset: record.offset,
                len: record.payload_len,
                mtime: record.mtime,
            });
        }
        active.records.extend(records);
        self.active = Some(active);
        Ok(locs)
    }

    /// Gives up a segment after a failed write. The records may have reached the disk anyway, so
    /// they are marked dead before anything else is acknowledged.
    fn abandon(&mut self, id: u64, records: &[Record]) {
        if let Some(info) = self.segments.get_mut(&id) {
            info.closed = true;
        }
        let dead = records.iter().map(|record| Dead::At {
            segment: id,
            offset: record.offset,
            bytes: 0,
        });
        let dead: Vec<Dead> = dead.collect();
        // They never counted as live; this balances the removal below.
        if let Some(info) = self.segments.get_mut(&id) {
            let added = u64::try_from(records.len()).unwrap_or(0);
            info.live_records = info.live_records.saturating_add(added);
        }
        // On failure the store is read-only, so nothing else gets acknowledged.
        let _ = self.record_dead(&dead);
    }

    pub(crate) fn mark_live(&mut self, segment: u64, bytes: u64) {
        if let Some(info) = self.segments.get_mut(&segment) {
            info.live_records = info.live_records.saturating_add(1);
            info.live_bytes = info.live_bytes.saturating_add(bytes);
            info.record_bytes = info.record_bytes.saturating_add(bytes);
        }
    }

    pub(crate) fn create_segment(&mut self, kind: Kind) -> io::Result<Active<V::File>> {
        let id = self.next_id;
        self.next_id = id.saturating_add(1);
        let header = SegmentHeader {
            id,
            uuid: self.shared.uuid,
            kind,
            created: unix_time(),
        };
        let file = match segment::create(&self.shared.vfs, &header) {
            Ok(file) => file,
            Err(error) => {
                tracing::error!(segment = id, %error, "cannot create a new segment file");
                if self.append_log(&[Entry::Retire { segment: id }]).is_ok() {
                    self.retired.insert(id);
                    self.unlinks.push(id);
                }
                return Err(error);
            }
        };
        // Records the new id floor, so that a missing segment is noticed later.
        self.append_log(&[])?;
        Ok(Active {
            id,
            file,
            seed: header.seed(),
            end: BLOCK_U64,
            batch: 0,
            records: Vec::new(),
        })
    }

    /// Ends the segment in use. The next write starts a new one.
    pub(crate) fn seal_active(&mut self) {
        if let Some(active) = self.active.take() {
            self.seal(&active);
        }
    }

    /// Adds a footer, so that the next start does not have to scan. Optional: failure is harmless.
    fn seal(&mut self, active: &Active<V::File>) {
        let sealed = segment::seal(
            &active.file,
            active.seed,
            active.end,
            &active.records,
            active.batch,
        );
        if let Some(info) = self.segments.get_mut(&active.id) {
            info.closed = true;
            match sealed {
                Ok(size) => info.size = size,
                Err(error) => {
                    tracing::warn!(segment = active.id, %error, "cannot complete this segment: the next start has to read all of it");
                }
            }
        }
    }

    /// Records dead positions durably, then updates the counts.
    pub(crate) fn record_dead(&mut self, dead: &[Dead]) -> io::Result<()> {
        if dead.is_empty() {
            return Ok(());
        }
        let entries = dead.iter().filter_map(|dead| match *dead {
            Dead::At {
                segment, offset, ..
            } => Some(Entry::Delete { segment, offset }),
            Dead::Write(_) => None,
        });
        let entries: Vec<Entry> = entries.collect();
        self.append_log(&entries)?;
        for dead in dead {
            self.mark_dead(*dead);
        }
        Ok(())
    }

    pub(crate) fn mark_dead(&mut self, dead: Dead) {
        if let Dead::At {
            segment,
            offset,
            bytes,
        } = dead
            && let Some(info) = self.segments.get_mut(&segment)
        {
            info.live_records = info.live_records.saturating_sub(1);
            info.live_bytes = info.live_bytes.saturating_sub(bytes);
            info.dead.push(offset);
        }
    }

    /// Adds entries to the delete log. If that fails, starts a new generation with the same
    /// entries and keeps the old file. If that fails too, the disk may contradict the index, so
    /// the store becomes read-only.
    fn append_log(&mut self, entries: &[Entry]) -> io::Result<()> {
        let blocks = encode_blocks(entries, self.next_id, &mut self.log_sequence);
        if let Some(log) = &mut self.log {
            match log.append(&blocks) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let generation = log.generation;
                    tracing::error!(generation, %error, "cannot write to the delete log, trying a new file");
                }
            }
        }
        match self.start_generation(&blocks) {
            Ok(old) => {
                self.old_logs.extend(old);
                Ok(())
            }
            Err(error) => {
                self.shared.make_read_only("cannot write the delete log");
                Err(error)
            }
        }
    }

    /// Switches to a new generation. Returns the number of the one it replaces.
    fn start_generation(&mut self, blocks: &[u8]) -> io::Result<Option<u64>> {
        let generation = self.next_generation;
        self.next_generation = generation.saturating_add(1);
        match LogFile::create(&self.shared.vfs, generation, blocks) {
            Ok(log) => {
                self.rotate_at = log.len.saturating_add(self.options.log_bytes);
                Ok(self.log.replace(log).map(|old| old.generation))
            }
            Err(error) => {
                // Whatever is in the file is true, so it can stay until the next rotation.
                self.old_logs.push(generation);
                Err(error)
            }
        }
    }

    /// Writes a generation with everything that still matters and removes the older ones.
    pub(crate) fn rotate_log(&mut self) -> io::Result<()> {
        let retired = self.retired.iter().map(|id| Entry::Retire { segment: *id });
        let dead = self.segments.iter().flat_map(|(id, info)| {
            info.dead.iter().map(|offset| Entry::Delete {
                segment: *id,
                offset: *offset,
            })
        });
        let entries: Vec<Entry> = retired.chain(dead).collect();
        let blocks = encode_blocks(&entries, self.next_id, &mut self.log_sequence);
        let replaced = self.start_generation(&blocks)?;
        self.old_logs.extend(replaced);
        for generation in std::mem::take(&mut self.old_logs) {
            unlink(&self.shared.vfs, &deletelog::path(generation));
        }
        sync_dir(&self.shared.vfs, deletelog::DIR);
        Ok(())
    }

    /// Housekeeping that no reply waits for.
    pub(crate) fn maintain(&mut self) {
        if self.shared.is_read_only() {
            return;
        }
        // A source must stay until the output is finished or retired itself.
        let compacting = |id| {
            let running = self.compaction.as_ref();
            running.is_some_and(|running| running.sources.contains(id))
        };
        let is_dead = |info: &Segment| info.closed && !info.incomplete && info.live_records == 0;
        let dead = self.segments.iter();
        let dead = dead.filter(|(id, info)| is_dead(info) && !compacting(id));
        let dead: Vec<u64> = dead.map(|(id, _)| *id).collect();
        if !dead.is_empty() && self.retire(&dead).is_err() {
            return;
        }
        self.unlink_retired();
        if self
            .log
            .as_ref()
            .is_some_and(|log| log.len > self.rotate_at)
            && let Err(error) = self.rotate_log()
        {
            tracing::warn!(%error, "cannot rewrite the delete log, continuing with the old one");
            self.rotate_at = self.rotate_at.saturating_add(self.options.log_bytes);
        }
    }

    /// Declares segments gone. Their files are removed later.
    pub(crate) fn retire(&mut self, ids: &[u64]) -> io::Result<()> {
        let entries = ids.iter().map(|id| Entry::Retire { segment: *id });
        self.append_log(&entries.collect::<Vec<_>>())?;
        for id in ids {
            self.segments.remove(id);
            self.retired.insert(*id);
            self.unlinks.push(*id);
        }
        Ok(())
    }

    /// Removes the files of retired segments that nobody is reading.
    pub(crate) fn unlink_retired(&mut self) {
        if self.unlinks.is_empty() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        self.unlinks.retain(|id| {
            let free = shared.release_segment(*id);
            if free {
                unlink(&shared.vfs, &segment::path(*id));
            }
            !free
        });
        sync_dir(&shared.vfs, segment::DIR);
    }

    /// Seals the segment in use and releases the store.
    pub fn close(mut self) {
        self.seal_active();
    }
}

fn len_u32(body: &Bytes) -> u32 {
    // Larger bodies are refused before they get here.
    u32::try_from(body.len()).unwrap_or(u32::MAX)
}

/// Zeros from `end` to the next multiple of `unit`.
pub(crate) fn padding(end: u64, unit: u64) -> &'static [u8] {
    let len = align(end, unit).saturating_sub(end);
    ZEROS
        .get(..usize::try_from(len).unwrap_or(BLOCK))
        .unwrap_or_default()
}

/// Removes a file that no longer matters. The next start tries again.
fn unlink(vfs: &impl Vfs, path: &Path) {
    match vfs.unlink(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(path = %path.display(), %error, "cannot remove a file that is not needed any more, trying again at the next start");
        }
        _ => {}
    }
}

fn sync_dir(vfs: &impl Vfs, dir: &str) {
    if let Err(error) = vfs.sync_dir(Path::new(dir)) {
        tracing::warn!(dir, %error, "cannot make sure that the changes in this folder are on the disk");
    }
}
