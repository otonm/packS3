//! Runs an [`Engine`] on its own thread and feeds it batches.

use crate::commit::{Engine, Op, Options};
use crate::error::{OpenError, StoreError};
use crate::read::Reader;
use crate::vfs::Vfs;
use parking_lot::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

/// Operations that can wait for the committer.
pub const QUEUE_LEN: usize = 256;
const BATCH_BYTES: usize = 32 << 20;
const BATCH_OPS: usize = 64;

/// A store with its committer thread.
pub struct Store<V: Vfs> {
    reader: Reader<V>,
    queue: Mutex<Option<SyncSender<Op>>>,
    committer: Mutex<Option<JoinHandle<()>>>,
}

impl<V: Vfs> Store<V> {
    /// Opens a store and starts its committer.
    ///
    /// # Errors
    /// See [`Engine::open`].
    pub fn open(vfs: V, options: Options) -> Result<Self, OpenError> {
        let engine = Engine::open(vfs, options)?;
        let reader = engine.reader();
        let (sender, receiver) = sync_channel(QUEUE_LEN);
        let committer = std::thread::Builder::new()
            .name("committer".into())
            .spawn(move || commit_loop(engine, &receiver))
            .map_err(OpenError::io("committer thread"))?;
        Ok(Self {
            reader,
            queue: Mutex::new(Some(sender)),
            committer: Mutex::new(Some(committer)),
        })
    }

    /// Read access.
    #[must_use]
    pub fn reader(&self) -> &Reader<V> {
        &self.reader
    }

    /// Queues a change. Never blocks; the outcome goes to the operation's reply.
    ///
    /// # Errors
    /// `Busy` if [`QUEUE_LEN`] operations are waiting, `ShuttingDown` after [`Self::shutdown`].
    pub fn submit(&self, op: Op) -> Result<(), StoreError> {
        let queue = self.queue.lock();
        let queue = queue.as_ref().ok_or(StoreError::ShuttingDown)?;
        queue.try_send(op).map_err(|error| match error {
            TrySendError::Full(_) => StoreError::Busy,
            TrySendError::Disconnected(_) => StoreError::ShuttingDown,
        })
    }

    /// Finishes queued operations, seals the segment in use and releases the store.
    pub fn shutdown(&self) {
        // Without a sender, the committer stops once the queue is empty.
        self.queue.lock().take();
        if let Some(committer) = self.committer.lock().take()
            && committer.join().is_err()
        {
            tracing::error!("the committer thread failed");
        }
    }
}

fn commit_loop<V: Vfs>(mut engine: Engine<V>, queue: &Receiver<Op>) {
    let bytes = |op: &Op| match op {
        Op::Put { body, .. } => body.len(),
        Op::Delete { .. } => 0,
    };
    let mut next = None;
    // Blocks without a timeout, so that an idle store does nothing at all.
    while let Some(first) = next.take().or_else(|| queue.recv().ok()) {
        let mut total = bytes(&first);
        let mut batch = vec![first];
        while batch.len() < BATCH_OPS {
            let Ok(op) = queue.try_recv() else { break };
            total = total.saturating_add(bytes(&op));
            if total > BATCH_BYTES {
                next = Some(op);
                break;
            }
            batch.push(op);
        }
        engine.apply_batch(batch);
    }
    engine.close();
}
