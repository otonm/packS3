//! Creating and opening a store. Trusts only what is known to be on the disk.

use crate::commit::{Engine, Options, Plan, Segment, Write, dead_at, record_bytes};
use crate::deletelog::{self, LogFile, LogState, encode_blocks};
use crate::error::OpenError;
use crate::format::{BLOCK, Record, Seed, StoreId, Uuid};
use crate::index::Loc;
use crate::key::ObjectKey;
use crate::read::Shared;
use crate::segment::{self, Loaded};
use crate::vfs::{Vfs, VfsFile};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;

const IDENTITY: &str = "STORE";

/// Turns an empty directory with the subdirectories `segments` and `deletes` into a store.
///
/// # Errors
/// Any I/O error, or if there is a store already.
pub fn create_store(vfs: &impl Vfs, uuid: [u8; 16], created: u64) -> io::Result<()> {
    // The log comes first, so that a store without one is always a damaged store.
    LogFile::create(vfs, 1, &encode_blocks(&[], 1, &mut 0))?;
    let file = vfs.create_new(Path::new(IDENTITY))?;
    let id = StoreId { uuid, created };
    file.write_all_vectored_at(&[&id.encode()], 0)?;
    file.sync_all()?;
    vfs.sync_dir(Path::new(""))
}

/// Checks the identity file and locks it.
pub(crate) fn open_identity<V: Vfs>(vfs: &V) -> Result<(V::File, Uuid), OpenError> {
    let error = || OpenError::io(IDENTITY);
    let file = match vfs.open_read(Path::new(IDENTITY)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(OpenError::NotAStore),
        file => file.map_err(error())?,
    };
    let mut block = [0; BLOCK];
    match file.read_exact_at(&mut block, 0) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(OpenError::DamagedIdentity);
        }
        read => read.map_err(error())?,
    }
    if StoreId::is_newer(&block) {
        return Err(OpenError::NewerVersion);
    }
    let id = StoreId::decode(&block).ok_or(OpenError::DamagedIdentity)?;
    if !file.try_lock().map_err(error())? {
        return Err(OpenError::Locked);
    }
    Ok((file, id.uuid))
}

/// Numbers of the files with this extension, in order. Other files are left alone.
pub(crate) fn numbered_files(
    vfs: &impl Vfs,
    dir: &str,
    extension: &str,
) -> Result<Vec<u64>, OpenError> {
    let mut numbers = Vec::new();
    for name in vfs.read_dir(Path::new(dir)).map_err(OpenError::io(dir))? {
        if let Some(number) = segment::number(&name, extension) {
            numbers.push(number);
        } else {
            tracing::warn!(
                dir,
                ?name,
                "ignoring a file in the data folder that is not part of the store"
            );
        }
    }
    numbers.sort_unstable();
    Ok(numbers)
}

/// Reads all generations of the delete log. Returns their numbers too.
pub(crate) fn read_logs(vfs: &impl Vfs) -> Result<(LogState, Vec<u64>), OpenError> {
    let mut log = LogState::default();
    let generations = numbered_files(vfs, deletelog::DIR, "log")?;
    for &generation in &generations {
        let path = deletelog::path(generation);
        let error = || OpenError::io(path.display().to_string());
        let file = vfs.open_read(&path).map_err(error())?;
        log.read(&file, generation).map_err(error())?;
    }
    Ok((log, generations))
}

impl LogState {
    /// The first id that was never used, and the segments that should be among `files` but are
    /// not.
    pub(crate) fn missing(&self, files: &[u64]) -> (u64, Vec<u64>) {
        let highest = files.last().copied().unwrap_or(0);
        let next_id = self.floor.max(highest.saturating_add(1)).max(1);
        let present: BTreeSet<u64> = files.iter().copied().collect();
        let gone = |id: &u64| !present.contains(id) && !self.retired.contains(id);
        (next_id, (1..next_id).filter(gone).collect())
    }
}

/// An intact record that may not be on disk.
struct Uncertain {
    segment: u64,
    record: Record,
}

/// A segment without a usable footer.
struct Unsealed {
    segment: u64,
    size: u64,
    records: Vec<Record>,
    last_batch: u32,
}

impl<V: Vfs> Engine<V> {
    /// Opens a store and repairs what a crash left behind.
    ///
    /// # Errors
    /// If this is not an intact store, it is in use, or segments are missing.
    pub fn open(vfs: V, options: Options) -> Result<Self, OpenError> {
        let (identity, uuid) = open_identity(&vfs)?;

        let (mut log, generations) = read_logs(&vfs)?;
        // Every block has a sequence number from 1, so 0 means that there was none.
        if log.sequence == 0 {
            if !options.accept_missing {
                return Err(OpenError::MissingLog);
            }
            tracing::error!("starting without a delete log: deleted objects may come back");
        }

        let mut files = numbered_files(&vfs, segment::DIR, "seg")?;
        let (next_id, missing) = log.missing(&files);
        if !missing.is_empty() {
            if !options.accept_missing {
                return Err(OpenError::MissingSegments(missing));
            }
            tracing::error!(
                ?missing,
                "giving up missing segments for good: verify the datastore in PBS, and make a new backup in Home Assistant"
            );
            log.retired.extend(missing);
        }

        let shared = Arc::new(Shared::new(vfs, uuid));
        let mut engine = Self::empty(shared, options, identity);
        engine.next_id = next_id;
        engine.log_sequence = log.sequence;
        engine.next_generation = generations.last().map_or(1, |last| last.saturating_add(1));
        engine.old_logs = generations;
        engine
            .unlinks
            .extend(files.extract_if(.., |id| log.retired.contains(id)));

        let (uncertain, unsealed) = engine.load_segments(&files, &mut log)?;
        engine.retired = log.retired;

        // From here on the disk changes. If it cannot, what was found is still worth reading.
        // The names of new segments may only be in memory. They must be on disk before the log
        // says that these ids are in use, or a crash would make segments look missing.
        let names = engine.shared.vfs.sync_dir(Path::new(segment::DIR));
        if let Err(error) = names.and_then(|()| engine.rotate_log()) {
            tracing::error!(%error, "cannot write to the data folder at startup");
            engine
                .shared
                .make_read_only("the delete log could not be written at startup");
        }
        engine.settle_uncertain(uncertain)?;
        if !engine.shared.is_read_only() {
            for segment in unsealed {
                engine.add_footer(&segment);
            }
        }
        engine.maintain();
        engine.count_segments();
        Ok(engine)
    }

    /// Fills the index with durable records. Returns what needs more work.
    fn load_segments(
        &mut self,
        ids: &[u64],
        log: &mut LogState,
    ) -> Result<(Vec<Uncertain>, Vec<Unsealed>), OpenError> {
        let mut uncertain = Vec::new();
        let mut unsealed = Vec::new();
        for ids in ids.chunks(self.options.load_threads.max(1)) {
            let shared = &*self.shared;
            let (retired, floor) = (&log.retired, log.floor);
            let load = |id| segment::load(&shared.vfs, &shared.uuid, id, retired, floor);
            let loaded: Vec<_> = if let [id] = ids {
                vec![load(*id)]
            } else {
                std::thread::scope(|scope| {
                    let threads: Vec<_> = ids.iter().map(|id| scope.spawn(|| load(*id))).collect();
                    let join = |thread: std::thread::ScopedJoinHandle<'_, _>| {
                        let failed = || io::Error::other("a thread failed");
                        thread
                            .join()
                            .unwrap_or_else(|_| Err(OpenError::io(segment::DIR)(failed())))
                    };
                    threads.into_iter().map(join).collect()
                })
            };
            for (&id, loaded) in ids.iter().zip(loaded) {
                let Some(loaded) = loaded? else {
                    log.retired.insert(id);
                    self.unlinks.push(id);
                    continue;
                };
                let dead = log.dead.remove(&id).unwrap_or_default();
                self.add_loaded(id, loaded, &dead, &mut uncertain, &mut unsealed)?;
            }
        }
        Ok((uncertain, unsealed))
    }

    fn add_loaded(
        &mut self,
        id: u64,
        loaded: Loaded,
        dead: &BTreeSet<u32>,
        uncertain: &mut Vec<Uncertain>,
        unsealed: &mut Vec<Unsealed>,
    ) -> Result<(), OpenError> {
        let info = Segment {
            closed: true,
            incomplete: loaded.incomplete,
            size: loaded.size,
            dead: dead.iter().copied().collect(),
            record_bytes: loaded
                .records
                .iter()
                .filter(|record| dead.contains(&record.offset))
                .map(|record| record_bytes(&record.key, record.payload_len))
                .sum(),
            ..Segment::default()
        };
        self.segments.insert(id, info);
        for record in &loaded.records {
            if !dead.contains(&record.offset) {
                // Segments come in ascending order, so a later position replaces an earlier one.
                self.mark_live(id, record_bytes(&record.key, record.payload_len));
                let loc = loc(id, record)?;
                if let Some(old) = self
                    .shared
                    .index
                    .insert(&record.key, loc, record.payload_crc)
                {
                    self.mark_dead(dead_at(&record.key, old));
                }
            }
        }
        for record in &loaded.uncertain {
            if !dead.contains(&record.offset) {
                self.mark_live(id, record_bytes(&record.key, record.payload_len));
                let record = record.clone();
                uncertain.push(Uncertain {
                    segment: id,
                    record,
                });
            }
        }
        if let Some(last_batch) = loaded.unsealed {
            let mut records = loaded.records;
            records.extend(loaded.uncertain);
            unsealed.push(Unsealed {
                segment: id,
                size: loaded.size,
                records,
                last_batch,
            });
        }
        Ok(())
    }

    /// Writes records that may not be on disk again. Only then do older versions die.
    fn settle_uncertain(&mut self, uncertain: Vec<Uncertain>) -> Result<(), OpenError> {
        let mut plan = Plan::default();
        let mut newest: BTreeMap<ObjectKey, Uncertain> = BTreeMap::new();
        for found in uncertain {
            let loc = loc(found.segment, &found.record)?;
            let key = found.record.key.clone();
            let durable = self.shared.index.get(&key).map(|found| found.loc);
            let position = |loc: Loc| (loc.segment, loc.offset);
            plan.dead.push(dead_at(&key, loc));
            // They come in ascending order, so the last one wins.
            if durable.is_none_or(|durable| position(durable) < position(loc)) {
                newest.insert(key, found);
            }
        }
        // Every record found is in `dead`, because its old copy is given up in any case.
        if plan.dead.is_empty() {
            return Ok(());
        }
        if self.shared.is_read_only() {
            return self.index_as_found(newest.values());
        }
        for (key, found) in &newest {
            let loc = loc(found.segment, &found.record)?;
            let body = match self.shared.read_record(key, loc) {
                Ok((body, _)) => body,
                Err(error) => {
                    tracing::error!(segment = found.segment, %error, "cannot read the objects that were written last");
                    self.shared
                        .make_read_only("the objects that were written last could not be read");
                    return self.index_as_found(newest.values());
                }
            };
            if let Some(old) = self.shared.index.get(key) {
                plan.dead.push(dead_at(key, old.loc));
            }
            plan.changes.insert(key.clone(), Some(plan.writes.len()));
            plan.writes.push(Write {
                key: key.clone(),
                body,
                crc: found.record.payload_crc,
                mtime: found.record.mtime,
            });
        }
        tracing::info!(
            records = plan.writes.len(),
            "writing the last objects again, because they may not be safely on the disk"
        );
        if let Err(error) = self.execute(&plan) {
            tracing::error!(%error, "cannot write the last objects again");
            self.shared
                .make_read_only("the objects that were written last could not be written again");
            self.index_as_found(newest.values())?;
        }
        Ok(())
    }

    /// Makes records readable where they are, without claiming that they are durable.
    fn index_as_found<'a>(
        &self,
        found: impl Iterator<Item = &'a Uncertain>,
    ) -> Result<(), OpenError> {
        for Uncertain { segment, record } in found {
            let loc = loc(*segment, record)?;
            self.shared
                .index
                .insert(&record.key, loc, record.payload_crc);
        }
        Ok(())
    }

    /// Adds a footer to a segment that was scanned, unless it is about to be removed.
    fn add_footer(&mut self, unsealed: &Unsealed) {
        let Some(info) = self.segments.get_mut(&unsealed.segment) else {
            return;
        };
        // Without a footer, an incomplete segment is searched again on every start.
        if info.live_records == 0 || info.incomplete {
            return;
        }
        let shared = &self.shared;
        let seed = Seed::new(&shared.uuid, unsealed.segment);
        let file = shared.vfs.open_append(&segment::path(unsealed.segment));
        let sealed = file.and_then(|file| {
            segment::seal(
                &file,
                seed,
                unsealed.size,
                &unsealed.records,
                unsealed.last_batch,
            )
        });
        match sealed {
            Ok(size) => info.size = size,
            Err(error) => {
                tracing::warn!(segment = unsealed.segment, %error, "cannot complete this segment: the next start has to read all of it again");
            }
        }
    }
}

pub(crate) fn loc(segment: u64, record: &Record) -> Result<Loc, OpenError> {
    let too_large = |_| OpenError::DamagedSegment(segment);
    Ok(Loc {
        segment: u32::try_from(segment).map_err(too_large)?,
        offset: record.offset,
        len: record.payload_len,
        mtime: record.mtime,
    })
}
