//! Pure file-trigger logic: no clock, no I/O, no bindings. The caller passes in
//! the time and the directory listings, runs the [`Action`]s the engine returns
//! (hash a file, deliver an event), and reports the results back.
//!
//! Per `(watch, path)` a file moves through: settling -> hashing -> in flight ->
//! done / failed, with a backoff state between retries. See the README and
//! `wit/handler.wit` for the delivery rules.

use crate::spec::{Spec, glob_match};
use std::collections::{BTreeMap, BTreeSet};

/// Longest retry delay, whatever `retry.backoff` and the attempt number say.
pub const MAX_BACKOFF_MS: u64 = 3_600_000;

/// One directory entry. `path` is relative to the granted folder and `/`
/// separated; patterns match its last component. `mtime` is opaque (only
/// compared for equality); `size` is in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub size: u64,
    pub mtime: u64,
}

/// An event for the workload's `handler.on-file`. Mirrors `file-event` in WIT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEvent {
    /// The content hash, the same on every retry.
    pub id: String,
    pub watch: String,
    pub path: String,
    pub size: u64,
    pub attempt: u32,
    pub missed: u32,
}

/// Ask the caller to hash a file's content, then call [`Engine::on_hashed`]
/// (or [`Engine::on_hash_failed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashRequest {
    pub watch: String,
    pub path: String,
    pub size: u64,
}

/// What the caller must do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Hash(HashRequest),
    Deliver(FileEvent),
}

/// The handler's answer, reported with [`Engine::on_result`]. `other` from the
/// WIT maps to `Failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Retry,
    Failed,
}

/// A file's state, for tests and `list`-style views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    /// Waiting for the size to stay unchanged for `settle`.
    Settling,
    /// A hash was requested.
    Hashing,
    /// An event was delivered and the result is pending.
    InFlight,
    /// Waiting to redeliver after a `retry`.
    Backoff,
    /// Handled successfully, or its content was already handled.
    Done,
    /// Given up (handler `failed`, retries exhausted, or hash failure).
    Failed,
    /// Not eligible: present at start without `startup-scan`, or over `max-file-size`.
    Ignored,
}

#[derive(Debug, Clone)]
enum Phase {
    Settling,
    Hashing,
    InFlight(FileEvent),
    Backoff { event: FileEvent, due_ms: u64 },
    Done,
    Failed,
    Ignored,
}

#[derive(Debug, Clone)]
struct Tracked {
    size: u64,
    mtime: u64,
    /// When the current size/mtime was first seen.
    stable_since: u64,
    phase: Phase,
    /// The file changed while an event or hash was pending.
    dirty: bool,
    /// The file vanished while an event was in flight.
    gone: bool,
}

#[derive(Debug, Clone)]
struct EngineConfig {
    settle_ms: u64,
    max_file_size: u64,
    startup_scan: bool,
    max_attempts: u32,
    backoff_ms: u64,
}

#[derive(Debug, Clone)]
struct WatchState {
    patterns: Vec<String>,
    files: BTreeMap<String, Tracked>,
    /// Content hashes already handled successfully for this watch.
    processed: BTreeSet<String>,
    /// The same hashes, in the order they were recorded (newest last).
    order: Vec<String>,
    /// Events given up since the last delivery.
    missed: u32,
    scanned: bool,
}

/// The file-trigger state machine.
#[derive(Debug, Clone)]
pub struct Engine {
    cfg: EngineConfig,
    watches: BTreeMap<String, WatchState>,
}

fn initial_phase(cfg: &EngineConfig, size: u64) -> Phase {
    if size > cfg.max_file_size {
        Phase::Ignored
    } else {
        Phase::Settling
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Delay before redelivery after delivery number `attempt` (1-based) failed.
fn backoff_delay(cfg: &EngineConfig, attempt: u32) -> u64 {
    let exp = attempt.saturating_sub(1).min(32);
    let factor = 1u64 << exp;
    cfg.backoff_ms.saturating_mul(factor).min(MAX_BACKOFF_MS)
}

impl WatchState {
    fn new(patterns: Vec<String>) -> Self {
        WatchState {
            patterns,
            files: BTreeMap::new(),
            processed: BTreeSet::new(),
            order: Vec::new(),
            missed: 0,
            scanned: false,
        }
    }

    /// Record a handled hash; its place in the order is that of its first record.
    fn note_handled(&mut self, hash: &str) {
        if self.processed.insert(hash.to_string()) {
            self.order.push(hash.to_string());
        }
    }

    fn matches(&self, path: &str) -> bool {
        let name = file_name(path);
        self.patterns.iter().any(|p| glob_match(p, name))
    }

    /// Is `hash` being handled (in flight or waiting to retry) for another path?
    fn hash_in_use(&self, hash: &str, except: &str) -> bool {
        self.files.iter().any(|(p, t)| {
            p != except
                && match &t.phase {
                    Phase::InFlight(e) | Phase::Backoff { event: e, .. } => e.id == hash,
                    _ => false,
                }
        })
    }

    fn observe(&mut self, cfg: &EngineConfig, now: u64, files: &[FileStat]) {
        let first = !self.scanned;
        self.scanned = true;
        let mut present: BTreeSet<&str> = BTreeSet::new();
        for f in files {
            if !self.matches(&f.path) || !present.insert(f.path.as_str()) {
                continue;
            }
            match self.files.get_mut(&f.path) {
                None => {
                    let phase = if first && !cfg.startup_scan {
                        Phase::Ignored
                    } else {
                        initial_phase(cfg, f.size)
                    };
                    let t = Tracked {
                        size: f.size,
                        mtime: f.mtime,
                        stable_since: now,
                        phase,
                        dirty: false,
                        gone: false,
                    };
                    self.files.insert(f.path.clone(), t);
                }
                Some(t) => {
                    t.gone = false;
                    if t.size != f.size || t.mtime != f.mtime {
                        t.size = f.size;
                        t.mtime = f.mtime;
                        t.stable_since = now;
                        match t.phase {
                            Phase::Hashing | Phase::InFlight(_) => t.dirty = true,
                            Phase::Backoff { .. } => {
                                // The pending retry is for old content: give it up.
                                self.missed += 1;
                                t.phase = initial_phase(cfg, f.size);
                            }
                            _ => t.phase = initial_phase(cfg, f.size),
                        }
                    }
                }
            }
        }
        let gone: Vec<String> = self
            .files
            .keys()
            .filter(|k| !present.contains(k.as_str()))
            .cloned()
            .collect();
        for path in gone {
            let Some(t) = self.files.get_mut(&path) else {
                continue;
            };
            // The handler may have moved or deleted a file whose event is in
            // flight: keep the entry so the result can still be recorded.
            let in_flight = matches!(t.phase, Phase::InFlight(_));
            let gives_up = matches!(t.phase, Phase::Hashing | Phase::Backoff { .. });
            if in_flight {
                t.gone = true;
            } else {
                if gives_up {
                    self.missed += 1;
                }
                self.files.remove(&path);
            }
        }
    }

    fn due(&mut self, cfg: &EngineConfig, now: u64, watch: &str, out: &mut Vec<Action>) {
        for (path, t) in self.files.iter_mut() {
            if t.gone {
                continue;
            }
            match &t.phase {
                Phase::Settling if now.saturating_sub(t.stable_since) >= cfg.settle_ms => {
                    t.phase = Phase::Hashing;
                    out.push(Action::Hash(HashRequest {
                        watch: watch.to_string(),
                        path: path.clone(),
                        size: t.size,
                    }));
                }
                Phase::Backoff { event, due_ms } if now >= *due_ms => {
                    let mut ev = event.clone();
                    ev.attempt += 1;
                    t.phase = Phase::InFlight(ev.clone());
                    out.push(Action::Deliver(ev));
                }
                _ => {}
            }
        }
    }
}

impl Engine {
    /// Build an engine from a parsed [`Spec`], with its declared watches.
    pub fn new(spec: &Spec) -> Engine {
        let cfg = EngineConfig {
            settle_ms: spec.settle_ms,
            max_file_size: spec.max_file_size,
            startup_scan: spec.startup_scan,
            max_attempts: spec.retry_max_attempts,
            backoff_ms: spec.retry_backoff_ms,
        };
        let watches = spec
            .watches
            .iter()
            .map(|w| (w.name.clone(), WatchState::new(w.patterns.clone())))
            .collect();
        Engine { cfg, watches }
    }

    /// Add a watch (declared or registered). Patterns must already be validated
    /// with `spec::parse_patterns`. Replaces an existing watch of that name only
    /// if the patterns differ; an identical one keeps its state. `startup-scan`
    /// applies to the first listing of every new watch.
    pub fn add_watch(&mut self, name: &str, patterns: Vec<String>) {
        if self
            .watches
            .get(name)
            .is_some_and(|w| w.patterns == patterns)
        {
            return;
        }
        self.watches
            .insert(name.to_string(), WatchState::new(patterns));
    }

    /// Drop a watch and all its state (unbind cleanup).
    pub fn remove_watch(&mut self, name: &str) {
        self.watches.remove(name);
    }

    /// Record a hash already handled (for example loaded from storage at start).
    pub fn mark_processed(&mut self, watch: &str, hash: &str) {
        if let Some(w) = self.watches.get_mut(watch) {
            w.note_handled(hash);
        }
    }

    /// Advance time. `listings` holds the current directory contents per watch;
    /// a watch with no entry is left untouched (for example its folder could not
    /// be read), and an entry with an empty list means the folder is empty.
    pub fn tick(&mut self, now_ms: u64, listings: &[(String, Vec<FileStat>)]) -> Vec<Action> {
        let mut out = Vec::new();
        for (watch, files) in listings {
            if let Some(w) = self.watches.get_mut(watch) {
                w.observe(&self.cfg, now_ms, files);
                w.due(&self.cfg, now_ms, watch, &mut out);
            }
        }
        out
    }

    /// The caller hashed a file. Returns the event to deliver, or `None` when the
    /// hash was already handled, is being handled for another path, or the file
    /// changed meanwhile.
    pub fn on_hashed(&mut self, watch: &str, path: &str, hash: &str) -> Option<Action> {
        let cfg = &self.cfg;
        let w = self.watches.get_mut(watch)?;
        if !matches!(w.files.get(path)?.phase, Phase::Hashing) {
            return None;
        }
        if w.files.get(path)?.dirty {
            let t = w.files.get_mut(path)?;
            t.dirty = false;
            t.phase = initial_phase(cfg, t.size);
            return None;
        }
        if w.processed.contains(hash) || w.hash_in_use(hash, path) {
            w.files.get_mut(path)?.phase = Phase::Done;
            return None;
        }
        let missed = std::mem::take(&mut w.missed);
        let t = w.files.get_mut(path)?;
        let ev = FileEvent {
            id: hash.to_string(),
            watch: watch.to_string(),
            path: path.to_string(),
            size: t.size,
            attempt: 1,
            missed,
        };
        t.phase = Phase::InFlight(ev.clone());
        Some(Action::Deliver(ev))
    }

    /// Hashing failed (file unreadable or vanished). The file is marked failed
    /// until it changes, and the event counts as missed.
    pub fn on_hash_failed(&mut self, watch: &str, path: &str) {
        let cfg = &self.cfg;
        let Some(w) = self.watches.get_mut(watch) else {
            return;
        };
        let Some(t) = w.files.get_mut(path) else {
            return;
        };
        if !matches!(t.phase, Phase::Hashing) {
            return;
        }
        if t.dirty {
            t.dirty = false;
            t.phase = initial_phase(cfg, t.size);
        } else {
            t.phase = Phase::Failed;
            w.missed += 1;
        }
    }

    /// The handler answered. `Ok` records the hash as processed; `Retry`
    /// schedules a redelivery with doubling backoff until `retry.max-attempts`,
    /// then gives up and counts the event as missed; `Failed` stops without
    /// counting it.
    pub fn on_result(&mut self, watch: &str, path: &str, outcome: Outcome, now_ms: u64) {
        let cfg = &self.cfg;
        let Some(w) = self.watches.get_mut(watch) else {
            return;
        };
        let Some(t) = w.files.get_mut(path) else {
            return;
        };
        let Phase::InFlight(event) = t.phase.clone() else {
            return;
        };
        let (dirty, gone) = (t.dirty, t.gone);
        t.dirty = false;
        let mut remove = gone;
        let mut count_missed = false;
        match outcome {
            Outcome::Ok => {
                // Disjoint fields of `w`, as `note_handled` does: `t` borrows `w.files`.
                if w.processed.insert(event.id.clone()) {
                    w.order.push(event.id.clone());
                }
                t.phase = if dirty {
                    initial_phase(cfg, t.size)
                } else {
                    Phase::Done
                };
            }
            Outcome::Failed => {
                t.phase = if dirty {
                    initial_phase(cfg, t.size)
                } else {
                    Phase::Failed
                };
            }
            Outcome::Retry => {
                if dirty || gone || event.attempt >= cfg.max_attempts {
                    count_missed = true;
                    t.phase = if dirty {
                        initial_phase(cfg, t.size)
                    } else {
                        Phase::Failed
                    };
                } else {
                    let due_ms = now_ms.saturating_add(backoff_delay(cfg, event.attempt));
                    t.phase = Phase::Backoff { event, due_ms };
                }
            }
        }
        if count_missed {
            w.missed += 1;
        }
        if remove {
            remove = !dirty;
        }
        if remove {
            w.files.remove(path);
        }
    }

    /// A file's state, if it is tracked.
    pub fn state(&self, watch: &str, path: &str) -> Option<FileState> {
        let t = self.watches.get(watch)?.files.get(path)?;
        Some(match t.phase {
            Phase::Settling => FileState::Settling,
            Phase::Hashing => FileState::Hashing,
            Phase::InFlight(_) => FileState::InFlight,
            Phase::Backoff { .. } => FileState::Backoff,
            Phase::Done => FileState::Done,
            Phase::Failed => FileState::Failed,
            Phase::Ignored => FileState::Ignored,
        })
    }

    /// Events given up for `watch` that the next delivery will report.
    pub fn pending_missed(&self, watch: &str) -> u32 {
        self.watches.get(watch).map_or(0, |w| w.missed)
    }

    /// Hashes handled successfully for `watch` (for persisting).
    pub fn processed(&self, watch: &str) -> Vec<String> {
        self.watches
            .get(watch)
            .map_or_else(Vec::new, |w| w.processed.iter().cloned().collect())
    }

    /// Hashes handled successfully for `watch`, in the order they were recorded
    /// (newest last), for persisting.
    pub fn handled_in_order(&self, watch: &str) -> Vec<String> {
        self.watches
            .get(watch)
            .map_or_else(Vec::new, |w| w.order.clone())
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
