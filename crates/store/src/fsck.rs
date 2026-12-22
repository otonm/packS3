//! Checking a store without changing it.

use crate::error::OpenError;
use crate::format::Record;
use crate::read::Shared;
use crate::recovery::{loc, numbered_files, open_identity, read_logs};
use crate::segment;
use crate::vfs::Vfs;

/// Reads everything that is still needed and reports what is damaged or missing. Returns the
/// number of objects. The store must not be in use.
///
/// # Errors
/// If this is not a store, it is in use, or its directories or delete log cannot be read.
pub fn fsck<V: Vfs>(vfs: V, report: &mut dyn FnMut(String)) -> Result<usize, OpenError> {
    let (_lock, uuid) = open_identity(&vfs)?;
    let (log, _) = read_logs(&vfs)?;
    if log.sequence == 0 {
        report(OpenError::MissingLog.to_string());
    }
    let files = numbered_files(&vfs, segment::DIR, "seg")?;
    let (_, missing) = log.missing(&files);
    for id in missing {
        report(format!("segment {id} is missing"));
    }

    let shared = Shared::new(vfs, uuid);
    for id in files {
        if log.retired.contains(&id) {
            continue;
        }
        let loaded = match segment::load(&shared.vfs, &uuid, id, &log.retired, log.floor) {
            Ok(Some(loaded)) => loaded,
            Ok(None) => continue,
            Err(error) => {
                report(error.to_string());
                continue;
            }
        };
        if loaded.damaged {
            report(format!("segment {id} is damaged"));
        }
        let dead = log.dead.get(&id);
        let is_live = |record: &&Record| !dead.is_some_and(|dead| dead.contains(&record.offset));
        let records = loaded.records.iter().chain(&loaded.uncertain);
        for record in records.filter(is_live) {
            let loc = loc(id, record)?;
            shared.index.insert(&record.key, loc, record.payload_crc);
            let problem = match shared.read_record(&record.key, loc) {
                Ok((_, true)) => continue,
                Ok((_, false)) => "damaged".to_owned(),
                Err(error) => format!("unreadable: {error}"),
            };
            let (bucket, key) = (record.key.bucket(), record.key.key());
            report(format!("{bucket}/{key} in segment {id} is {problem}"));
        }
    }
    Ok(shared.index.len())
}
