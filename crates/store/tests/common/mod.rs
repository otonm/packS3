//! Helpers for engine tests.
#![allow(dead_code, reason = "not every test file uses everything")]

pub(crate) mod model;

use bytes::Bytes;
use std::sync::mpsc;
use store::{
    Engine, ObjectKey, Op, OpenError, Options, PutMode, PutOutcome, StoreError, create_store,
};
use testkit::SimFs;

pub(crate) const EIO: i32 = 5;
pub(crate) const ENOSPC: i32 = 28;

pub(crate) fn options() -> Options {
    Options {
        segment_bytes: 64 << 10,
        segment_records: 100,
        log_bytes: 64 << 10,
        load_threads: 1,
        ..Options::default()
    }
}

/// A new, empty store.
pub(crate) fn new_store(seed: u64) -> SimFs {
    let fs = SimFs::new(&["", "segments", "deletes"], seed);
    create_store(&fs, *b"0123456789abcdef", 1).unwrap();
    fs
}

pub(crate) fn try_open(fs: &SimFs) -> Result<Engine<SimFs>, OpenError> {
    Engine::open(fs.clone(), options())
}

pub(crate) fn open(fs: &SimFs) -> Engine<SimFs> {
    try_open(fs).unwrap()
}

pub(crate) fn key(k: &str) -> ObjectKey {
    ObjectKey::new("b", k).unwrap()
}

/// A chunk key; `n` picks the digest.
pub(crate) fn chunk(n: u8) -> ObjectKey {
    let hex = format!("{n:02x}").repeat(32);
    key(&format!("ds/.chunks/{}/{hex}", &hex[..4]))
}

/// One operation in a batch.
#[derive(Debug, Clone)]
pub(crate) enum Do {
    Put(ObjectKey, Bytes),
    PutNew(ObjectKey, Bytes),
    Delete(Vec<ObjectKey>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Done {
    Stored,
    Exists,
    Deleted,
    Failed,
}

impl Done {
    pub(crate) fn ok(&self) -> bool {
        *self != Self::Failed
    }
}

/// Runs one batch and returns the replies in the order of the operations.
pub(crate) fn batch(engine: &mut Engine<SimFs>, todo: Vec<Do>) -> Vec<Done> {
    let mut replies = Vec::new();
    let mut ops = Vec::new();
    for todo in todo {
        let (tx, rx) = mpsc::channel();
        replies.push(rx);
        let put = |tx: mpsc::Sender<Done>| {
            Box::new(move |result: Result<PutOutcome, StoreError>| {
                tx.send(match result {
                    Ok(PutOutcome::Stored { .. }) => Done::Stored,
                    Ok(PutOutcome::AlreadyExists) => Done::Exists,
                    Err(_) => Done::Failed,
                })
                .unwrap();
            })
        };
        ops.push(match todo {
            Do::Put(key, body) => Op::Put {
                key,
                body,
                mode: PutMode::Replace,
                reply: put(tx),
            },
            Do::PutNew(key, body) => Op::Put {
                key,
                body,
                mode: PutMode::IfAbsent,
                reply: put(tx),
            },
            Do::Delete(keys) => Op::Delete {
                keys,
                reply: Box::new(move |result| {
                    tx.send(if result.is_ok() {
                        Done::Deleted
                    } else {
                        Done::Failed
                    })
                    .unwrap();
                }),
            },
        });
    }
    engine.apply_batch(ops);
    replies
        .iter()
        .map(|rx| rx.try_recv().expect("every operation gets a reply"))
        .collect()
}

pub(crate) fn put(engine: &mut Engine<SimFs>, key: &ObjectKey, body: &[u8]) -> Done {
    batch(
        engine,
        vec![Do::Put(key.clone(), Bytes::copy_from_slice(body))],
    )
    .remove(0)
}

pub(crate) fn put_new(engine: &mut Engine<SimFs>, key: &ObjectKey, body: &[u8]) -> Done {
    batch(
        engine,
        vec![Do::PutNew(key.clone(), Bytes::copy_from_slice(body))],
    )
    .remove(0)
}

pub(crate) fn delete(engine: &mut Engine<SimFs>, key: &ObjectKey) -> Done {
    batch(engine, vec![Do::Delete(vec![key.clone()])]).remove(0)
}

pub(crate) fn get(engine: &Engine<SimFs>, key: &ObjectKey) -> Option<Vec<u8>> {
    engine
        .reader()
        .get(key)
        .unwrap()
        .map(|object| object.body.to_vec())
}
