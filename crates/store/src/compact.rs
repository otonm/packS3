//! Compaction.

use crate::commit::Engine;
use crate::vfs::Vfs;

impl<V: Vfs> Engine<V> {
    /// Not written yet.
    pub fn compact(&mut self) -> Option<u64> {
        let _ = &self.segments;
        None
    }

    /// Not written yet.
    pub fn wants_compaction(&self) -> bool {
        !self.shared.is_read_only()
    }
}
