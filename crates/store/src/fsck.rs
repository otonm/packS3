//! Checking a store without changing it.

use crate::error::OpenError;
use crate::format::Record;
use crate::read::Shared;
use crate::recovery::{loc, numbered_files, open_identity, read_logs};
use crate::segment;
use crate::vfs::Vfs;

/// Something that [`fsck`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// Certainly damage.
    Problem(String),
    /// The last thing written is incomplete. This is normal after a crash, otherwise it is damage.
    Unfinished(String),
}

/// Reads everything that is still needed and reports what is damaged or missing. Returns the
/// number of objects. The store must not be in use.
///
/// # Errors
/// If this is not a store, it is in use, or its directories or delete log cannot be read.
pub fn fsck<V: Vfs>(vfs: V, report: &mut dyn FnMut(Finding)) -> Result<usize, OpenError> {
    let (_lock, uuid) = open_identity(&vfs)?;
    let (log, _) = read_logs(&vfs)?;
    if log.sequence == 0 {
        report(Finding::Problem(OpenError::MissingLog.to_string()));
    }
    if log.damaged > 0 {
        let text = "the delete log is damaged: deleted objects may come back";
        report(Finding::Problem(text.into()));
    }
    if log.cut_off {
        let text = "the last entry of the delete log is incomplete";
        report(Finding::Unfinished(text.into()));
    }
    let files = numbered_files(&vfs, segment::DIR, "seg")?;
    let (_, missing) = log.missing(&files);
    for id in missing {
        report(Finding::Problem(format!("segment {id} is missing")));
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
                report(Finding::Problem(error.to_string()));
                continue;
            }
        };
        if loaded.damaged {
            report(Finding::Problem(format!("segment {id} is damaged")));
        }
        if loaded.cut_off {
            let text = format!("the end of segment {id} is incomplete");
            report(Finding::Unfinished(text));
        }
        let dead = log.dead.get(&id);
        let is_live = |record: &&Record| !dead.is_some_and(|dead| dead.contains(&record.offset));
        for record in loaded.dropped.iter().filter(is_live) {
            let (bucket, key) = (record.key.bucket(), record.key.key().escape_debug());
            let text = format!("{bucket}/{key} in segment {id} is incomplete");
            report(Finding::Unfinished(text));
        }
        let records = loaded.records.iter().chain(&loaded.uncertain);
        for record in records.filter(is_live) {
            let loc = loc(id, record)?;
            shared.index.insert(&record.key, loc, record.payload_crc);
            let state = match shared.read_record(&record.key, loc) {
                Ok((_, true)) => continue,
                Ok((_, false)) => "damaged".to_owned(),
                Err(error) => format!("unreadable: {error}"),
            };
            let (bucket, key) = (record.key.bucket(), record.key.key().escape_debug());
            report(Finding::Problem(format!(
                "{bucket}/{key} in segment {id} is {state}"
            )));
        }
    }
    Ok(shared.index.len())
}
