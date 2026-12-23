//! Compaction: copies what is still needed out of old segments, so that they can be removed.
//!
//! It runs on the committer's thread, one record at a time, while there is nothing else to do.

use crate::commit::{Active, Dead, Engine, Segment, dead_at, padding, record_bytes};
use crate::format::{Kind, MAX_SOURCES, Record, Seed, align};
use crate::index::Loc;
use crate::segment::{self, BLOCK_U64};
use crate::vfs::{Vfs, VfsFile};
use std::io;

/// A compaction that has started. Until it is finished, its output does not count.
pub(crate) struct Compaction<F> {
    pub(crate) sources: Vec<u64>,
    /// What is left to copy, last one first.
    todo: Vec<(Loc, Record)>,
    output: Active<F>,
    /// Where the records in the output came from.
    origins: Vec<Loc>,
    /// Bytes written since the last sync.
    unsynced: u64,
}

impl Segment {
    fn is_mostly_dead(&self) -> bool {
        self.live_bytes < self.record_bytes.saturating_sub(self.live_bytes)
    }
}

impl<V: Vfs> Engine<V> {
    /// Whether [`Self::compact`] may have something to do. After it had nothing to do or failed,
    /// this stays false until the next change, so that an idle store is not touched.
    #[must_use]
    pub fn wants_compaction(&self) -> bool {
        self.may_compact && !self.shared.is_read_only()
    }

    /// Does a small part of the work. Returns the number of bytes copied, or nothing if there is
    /// nothing to do for now.
    pub fn compact(&mut self) -> Option<u64> {
        if !self.wants_compaction() {
            return None;
        }
        let result = match self.compaction.take() {
            None => self.start_compaction(),
            Some(compaction) if compaction.todo.is_empty() => self.finish_compaction(compaction),
            Some(compaction) => self.copy_record(compaction),
        };
        let copied = result.unwrap_or_else(|error| {
            tracing::error!(%error, "taking back space from old segments failed, no backups are affected");
            None
        });
        if copied.is_none() {
            // Files that were being read when their segments were given up.
            self.unlink_retired();
        }
        self.may_compact = copied.is_some() || !self.unlinks.is_empty();
        copied
    }

    /// Picks segments that are mostly dead, or several small ones, whose live records fit into one
    /// new segment.
    fn choose_sources(&self) -> Vec<u64> {
        let small = self.options.segment_bytes / 4;
        let suitable = |info: &Segment| {
            info.closed && !info.incomplete && (info.is_mostly_dead() || info.record_bytes < small)
        };
        let mut candidates: Vec<_> = self.segments.iter().filter(|(_, i)| suitable(i)).collect();
        candidates.sort_by_key(|(_, info)| info.live_bytes);
        let (mut bytes, mut records) = (BLOCK_U64, 0);
        candidates.retain(|(_, info)| {
            let (more_bytes, more_records) = (
                info.live_bytes.saturating_add(bytes),
                info.live_records.saturating_add(records),
            );
            let limit = u64::try_from(self.options.segment_records).unwrap_or(u64::MAX);
            let fits = more_bytes <= self.options.segment_bytes && more_records <= limit;
            if fits {
                (bytes, records) = (more_bytes, more_records);
            }
            fits
        });
        candidates.truncate(MAX_SOURCES);
        if candidates.len() < 2 {
            // One small segment is no reason, but a mostly dead one always is.
            candidates = self.segments.iter().filter(|(_, i)| suitable(i)).collect();
            candidates.retain(|(_, info)| info.is_mostly_dead());
            candidates.sort_by_key(|(_, info)| info.live_bytes);
            candidates.truncate(1);
        }
        candidates.iter().map(|(id, _)| **id).collect()
    }

    fn start_compaction(&mut self) -> io::Result<Option<u64>> {
        let sources = self.choose_sources();
        if sources.is_empty() {
            return Ok(None);
        }
        let needed = self.options.segment_bytes.saturating_mul(2);
        if self.shared.vfs.free_bytes()? < needed {
            tracing::warn!("not enough free space for compaction");
            return Ok(None);
        }
        let mut todo = Vec::new();
        for id in &sources {
            match self.live_records(*id) {
                Ok(records) => todo.extend(records),
                Err(error) => {
                    self.leave_alone(*id, &error);
                    return Ok(Some(0));
                }
            }
        }
        todo.reverse();
        tracing::info!(?sources, records = todo.len(), "compaction started");
        // What is written from now on gets a higher number than the output, so that it wins even
        // if the delete log is damaged later.
        self.seal_active();
        let output = self.create_segment(Kind::Compacted {
            sources: sources.clone(),
        })?;
        self.compaction = Some(Compaction {
            sources,
            todo,
            output,
            origins: Vec::new(),
            unsynced: 0,
        });
        Ok(Some(0))
    }

    /// The records of a sealed segment that the index points to, in order.
    fn live_records(&self, id: u64) -> io::Result<Vec<(Loc, Record)>> {
        let file = self.shared.segment_file(id)?;
        let seed = Seed::new(&self.shared.uuid, id);
        let records = segment::sealed_records(&*file, seed)?.unwrap_or_default();
        let live = records.into_iter().filter_map(|record| {
            let loc = self.shared.index.get(&record.key)?.loc;
            let here = u64::from(loc.segment) == id && loc.offset == record.offset;
            here.then_some((loc, record))
        });
        let live: Vec<_> = live.collect();
        // Whatever is missing here would be lost.
        let expected = self.segments.get(&id).map(|info| info.live_records);
        if u64::try_from(live.len()).ok() != expected {
            return Err(io::Error::other("the footer is damaged or missing"));
        }
        Ok(live)
    }

    /// Excludes a segment until the next start.
    fn leave_alone(&mut self, id: u64, error: &io::Error) {
        tracing::error!(segment = id, %error, "this segment cannot be compacted");
        if let Some(info) = self.segments.get_mut(&id) {
            info.incomplete = true;
        }
    }

    fn copy_record(&mut self, mut compaction: Compaction<V::File>) -> io::Result<Option<u64>> {
        let mut copied = 0;
        if let Some((loc, record)) = compaction.todo.pop()
            && self.is_current(loc, &record)
        {
            let body = match self.shared.read_record(&record.key, loc) {
                Ok((body, intact)) => {
                    if !intact {
                        let (key, segment) = (record.key.key(), loc.segment);
                        tracing::error!(key, segment, "copying a damaged object as it is");
                    }
                    body
                }
                Err(error) => {
                    self.leave_alone(loc.segment.into(), &error);
                    self.give_up(compaction.output.id)?;
                    return Ok(Some(0));
                }
            };
            let sync_after = self.options.segment_bytes / 32;
            if let Err(error) = compaction.append(loc, record, &body, sync_after) {
                self.give_up(compaction.output.id)?;
                return Err(error);
            }
            copied = body.len().try_into().unwrap_or(u64::MAX);
        }
        self.compaction = Some(compaction);
        Ok(Some(copied))
    }

    fn is_current(&self, loc: Loc, record: &Record) -> bool {
        let found = self.shared.index.get(&record.key);
        found.is_some_and(|found| found.loc == loc)
    }

    /// Makes sure that an unfinished output never counts, whatever happens to its sources.
    fn give_up(&mut self, output: u64) -> io::Result<()> {
        self.retire(&[output])?;
        self.unlink_retired();
        Ok(())
    }

    fn finish_compaction(&mut self, compaction: Compaction<V::File>) -> io::Result<Option<u64>> {
        let Compaction {
            sources,
            output,
            origins,
            ..
        } = compaction;
        let id = output.id;
        let sealed = segment::seal(
            &output.file,
            output.seed,
            output.end,
            &output.records,
            output.batch,
        );
        let size = match sealed {
            Ok(size) => size,
            Err(error) => {
                self.give_up(id)?;
                return Err(error);
            }
        };
        let info = Segment {
            closed: true,
            size,
            ..Segment::default()
        };
        self.segments.insert(id, info);
        let segment = u32::try_from(id).map_err(io::Error::other)?;
        let mut moved = Vec::new();
        let mut dead: Vec<Dead> = Vec::new();
        for (origin, record) in origins.into_iter().zip(&output.records) {
            self.mark_live(id, record_bytes(&record.key, record.payload_len));
            let loc = Loc {
                segment,
                offset: record.offset,
                ..origin
            };
            if self.is_current(origin, record) {
                moved.push((record, loc));
            } else {
                dead.push(dead_at(&record.key, loc));
            }
        }
        // From the moment the sources are retired, the output counts. What changed since it was
        // copied must be known as dead by then.
        self.record_dead(&dead)?;
        self.retire(&sources)?;
        for (record, loc) in moved {
            self.shared
                .index
                .insert(&record.key, loc, record.payload_crc);
        }
        self.maintain();
        self.count_segments();
        let mut stats = self.shared.stats.lock();
        stats.compactions = stats.compactions.saturating_add(1);
        tracing::info!(output = id, size, "compaction finished");
        Ok(Some(0))
    }
}

impl<F: VfsFile> Compaction<F> {
    fn append(
        &mut self,
        origin: Loc,
        mut record: Record,
        body: &[u8],
        sync_after: u64,
    ) -> io::Result<()> {
        let output = &mut self.output;
        let start = output.end;
        // The checksum stays the same, so that damage remains visible.
        record.offset = u32::try_from(start).map_err(io::Error::other)?;
        let batch = output.batch.saturating_add(1);
        let head = record.encode_head(output.seed, batch);
        let end = align(record.end(), 8);
        let bufs = [&*head, body, padding(record.end(), 8)];
        output.file.write_all_vectored_at(&bufs, start)?;
        output.end = end;
        output.records.push(record);
        self.origins.push(origin);
        self.unsynced = self.unsynced.saturating_add(end.saturating_sub(start));
        // Many small syncs instead of a big one, which an upload might have to wait for. Synced
        // blocks are not written again.
        if self.unsynced >= sync_after {
            output
                .file
                .write_all_vectored_at(&[padding(end, BLOCK_U64)], end)?;
            output.file.sync_all()?;
            output.end = align(end, BLOCK_U64);
            output.batch = batch;
            self.unsynced = 0;
        }
        Ok(())
    }
}
