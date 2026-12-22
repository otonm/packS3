//! What a store may contain, given what was acknowledged.

use super::{Do, Done, batch, get, key, put, try_open};
use std::collections::BTreeMap;
use store::{Engine, ObjectKey, Options};
use testkit::{OpKind, SimFs};

type State = Option<Vec<u8>>;

/// For every key, the states it may be in. More than one if an operation failed or was cut off.
#[derive(Debug, Clone, Default)]
pub(crate) struct Model {
    allowed: BTreeMap<ObjectKey, Vec<State>>,
}

impl Model {
    fn states(&mut self, key: &ObjectKey) -> &mut Vec<State> {
        self.allowed
            .entry(key.clone())
            .or_insert_with(|| vec![None])
    }

    fn set(&mut self, key: &ObjectKey, state: State, acknowledged: bool) {
        let states = self.states(key);
        if acknowledged {
            states.clear();
        }
        states.push(state);
    }

    /// Records the outcome of a batch.
    fn record(&mut self, todo: &[Do], done: &[Done]) {
        for (todo, done) in todo.iter().zip(done) {
            match todo {
                Do::PutNew(key, _) if *done == Done::Exists => {
                    let states = self.states(key);
                    states.retain(Option::is_some);
                    assert!(!states.is_empty(), "{key:?} cannot exist");
                }
                // The key certainly exists, so nothing may be written, whatever the outcome.
                Do::PutNew(key, _) if self.states(key).iter().all(Option::is_some) => {}
                Do::Put(key, body) | Do::PutNew(key, body) => {
                    self.set(key, Some(body.to_vec()), done.ok());
                }
                Do::Delete(keys) => {
                    for key in keys {
                        self.set(key, None, done.ok());
                    }
                }
            }
        }
    }

    /// Checks everything the engine serves. If it accepts changes, then what it serves is durable
    ///, so from now on nothing else is allowed. `context` names the case.
    pub(crate) fn check(&mut self, engine: &Engine<SimFs>, settled: bool, context: &str) {
        let mut listed = Vec::new();
        for (key, states) in &mut self.allowed {
            let found = get(engine, key);
            assert!(
                states.contains(&found),
                "{context}: {key:?} is {found:?}, not {states:?}"
            );
            if found.is_some() {
                listed.push(key.key().to_owned());
            }
            if settled && !engine.reader().is_read_only() {
                *states = vec![found];
            }
        }
        let entries = engine.reader().list("b", "", "", 1000).entries;
        let entries: Vec<_> = entries.into_iter().map(|e| e.key).collect();
        assert_eq!(entries, listed, "{context}");
    }
}

/// One step of a scenario.
#[derive(Debug, Clone)]
pub(crate) enum Step {
    Batch(Vec<Do>),
    /// Clean shutdown and start.
    Restart,
    /// The process dies, the kernel survives.
    Kill,
    /// The machine stops.
    PowerOff(u64),
    /// The nth operation of a kind from now fails.
    Fail(OpKind, u64, i32),
    /// Up to this many steps of compaction.
    Compact(u8),
}

/// A store and its model.
pub(crate) struct World {
    pub(crate) fs: SimFs,
    pub(crate) model: Model,
    pub(crate) options: Options,
    pub(crate) engine: Option<Engine<SimFs>>,
}

impl World {
    pub(crate) fn new(fs: SimFs, options: Options) -> Self {
        let mut world = Self {
            fs,
            model: Model::default(),
            options,
            engine: None,
        };
        world.open();
        world
    }

    fn open(&mut self) {
        self.engine = None;
        self.engine = Engine::open(self.fs.clone(), self.options.clone()).ok();
        // Nothing can be read once the disk has stopped.
        if let Some(engine) = self.engine.as_ref().filter(|_| self.fs.is_running()) {
            self.model.check(engine, true, "after start");
        }
    }

    /// Runs a step. Everything still works as described if the disk stopped answering.
    pub(crate) fn step(&mut self, step: &Step) {
        match step {
            Step::Batch(todo) => {
                if let Some(engine) = &mut self.engine {
                    let done = batch(engine, todo.clone());
                    self.model.record(todo, &done);
                    if self.fs.is_running() {
                        self.model.check(engine, false, "after a batch");
                    }
                }
            }
            Step::Restart => {
                if let Some(engine) = self.engine.take() {
                    engine.close();
                }
                self.open();
            }
            Step::Kill => {
                self.assert_no_rewrites();
                self.fs = self.fs.process_crash();
                self.open();
            }
            Step::PowerOff(seed) => {
                self.assert_no_rewrites();
                self.fs = self.fs.crash(*seed);
                self.open();
            }
            Step::Fail(op, n, errno) => self.fs.fail_nth(*op, *n, *errno),
            Step::Compact(steps) => {
                if let Some(engine) = &mut self.engine {
                    // The last step is the one that finds nothing to do.
                    let _ = (0..*steps).any(|_| engine.compact().is_none());
                    if self.fs.is_running() {
                        self.model.check(engine, false, "after compaction");
                    }
                }
            }
        }
    }

    pub(crate) fn assert_no_rewrites(&self) {
        assert_eq!(
            self.fs.rewritten_blocks(),
            0,
            "a synced block was rewritten"
        );
    }
}

/// Opens what is left after a crash, checks it, and makes sure that it still works.
pub(crate) fn check_after_crash(fs: &SimFs, model: &Model, options: &Options, context: &str) {
    let mut model = model.clone();
    let mut engine = Engine::open(fs.clone(), options.clone())
        .map_err(|e| format!("{context}: does not open: {e}"))
        .unwrap();
    assert!(!engine.reader().is_read_only(), "{context}");
    model.check(&engine, true, context);
    let new = key("written after the crash");
    assert_eq!(put(&mut engine, &new, b"new"), Done::Stored, "{context}");
    model.set(&new, Some(b"new".to_vec()), true);
    assert_eq!(
        fs.rewritten_blocks(),
        0,
        "{context}: a synced block was rewritten"
    );
    let again = Engine::open(fs.crash(1), options.clone()).unwrap();
    model.check(&again, true, &format!("{context}, then a second crash"));
}

/// Number of disk changes that starting takes.
pub(crate) fn changes_at_start(fs: &SimFs) -> u64 {
    let fs = fs.process_crash();
    drop(try_open(&fs));
    fs.changes()
}
