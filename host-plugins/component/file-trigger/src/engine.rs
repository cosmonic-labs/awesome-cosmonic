//! Change tracking and delivery as a pure state machine: no clock, no
//! filesystem, no bindings. The caller passes in the time (milliseconds on a
//! monotonic clock) and what it found in each folder, runs the scans and
//! deliveries the engine asks for, and reports how they ended.
//!
//! Each tracked path holds two states: the one last *delivered* (what the
//! workload was last told, or what was recorded when watching began) and the
//! one *current*ly observed. An event is the difference between them, so
//! changes between observations combine on their own, and nothing is lost
//! while a delivery waits: whatever the path holds when it can be delivered is
//! what is delivered.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;

use crate::spec::{Binding, Initial, Limits, WatchSpec};

/// The longest retry delay, whatever `retry.backoff` and the attempt say.
pub const MAX_BACKOFF_MS: u64 = 3_600_000;

/// A system-clock reading from file metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    pub seconds: i64,
    pub nanoseconds: u32,
}

/// What identifies one state of a file: a change to any part is a change to
/// the file. The status-change time moves on every write, rename and
/// permission change, so it catches a file replaced by one of the same size
/// and modification time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub size: u64,
    pub modified: Option<Stamp>,
    pub changed: Option<Stamp>,
}

/// One regular file a scan found, with its path relative to the watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub path: String,
    pub fingerprint: Fingerprint,
}

/// What a scan of a watch's folder found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scan {
    /// The files the watch covers. `complete` is `false` when the folder held
    /// more entries than `max-entries`, so `files` is a subset. `unreadable`
    /// names the subfolders and files, relative to the watch, that could not
    /// be read: nothing at or under them is listed, and nothing there is
    /// concluded to be gone.
    Listed {
        files: Vec<Seen>,
        complete: bool,
        unreadable: Vec<String>,
    },
    /// The folder does not exist: every file it held is gone.
    Missing,
    /// The folder could not be read. Nothing is concluded from it.
    Failed(String),
}

/// How a path differs from the state last delivered for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Created(Fingerprint),
    Modified(Fingerprint),
    Deleted,
}

/// Why a watch asks its workload to reconcile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Started,
    Overflow,
}

/// What an event says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Change { path: String, change: Change },
    Resync(Reason),
}

/// One handler call to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispatch {
    pub workload: String,
    pub watch: String,
    /// Which incarnation of the watch this is for, so a result that arrives
    /// after the watch was replaced is recognized as stale.
    pub generation: u64,
    pub id: String,
    pub attempt: u32,
    pub body: Body,
}

/// One folder scan to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanJob {
    pub workload: String,
    pub watch: String,
    pub generation: u64,
    pub spec: WatchSpec,
    pub max_entries: usize,
}

/// How a handler call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The handler returned `ok`.
    Handled,
    /// The handler asked for `retry`.
    Retry,
    /// The handler returned `failed` or `other`, or trapped.
    Failed,
    /// The handler did not return within `handler-timeout`, and the call was
    /// cancelled. Counts as `retry`.
    TimedOut,
    /// The workload could not be called, so nothing was asked.
    Undeliverable,
}

/// What the engine made of an [`Outcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// The event's state now counts as delivered.
    Done,
    /// The event will be delivered again in this many milliseconds.
    RetryIn(u64),
    /// The handler asked for a retry or timed out, but this was the last
    /// attempt. The event's state counts as delivered.
    Exhausted,
    /// The workload could not be called. `first` is `true` only for the first
    /// such delivery since the workload was last reachable.
    Blocked { first: bool },
    /// The watch or path changed under the delivery; nothing was recorded.
    Stale,
}

/// What a scan result changed, for logging.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    /// The folder could not be read, for the first time since it last could.
    pub failed: Option<String>,
    /// The folder can be read again after failing.
    pub recovered: bool,
    /// The folder went over `max-entries`.
    pub overflowed: bool,
    /// Subfolders and files that could not be read at this scan, and could at
    /// the one before.
    pub unreadable: Vec<String>,
    /// Subfolders and files that can be read again.
    pub readable_again: Vec<String>,
}

/// Which watches a bind began, kept and dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindReport {
    pub started: Vec<String>,
    pub kept: Vec<String>,
    pub dropped: Vec<String>,
}

/// Why a `reader` call is refused before the folder is touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderDenied {
    AccessDenied,
    UnknownWatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    Idle,
    /// A handler call is out. `target` is the state a change event describes.
    InFlight {
        id: String,
        attempt: u32,
        target: Option<Fingerprint>,
    },
    /// Waiting to be delivered again at `due`, after `retry` or an
    /// unreachable workload.
    Waiting {
        id: String,
        next_attempt: u32,
        target: Option<Fingerprint>,
        due: u64,
    },
}

#[derive(Clone, Debug)]
struct PathState {
    delivered: Option<Fingerprint>,
    current: Option<Fingerprint>,
    /// When `current` last changed.
    since: u64,
    flight: Slot,
}

impl PathState {
    fn idle_and_absent(&self) -> bool {
        self.delivered.is_none() && self.current.is_none() && self.flight == Slot::Idle
    }
}

#[derive(Clone, Debug)]
struct Watch {
    spec: WatchSpec,
    generation: u64,
    next_scan: u64,
    scanning: bool,
    /// When the folder was last read successfully.
    last_scan: Option<u64>,
    /// Whether the first listing has been recorded.
    baselined: bool,
    /// Whether the folder could not be read at the last scan.
    failing: bool,
    overflowing: bool,
    /// What could not be read at the last successful scan.
    unreadable: BTreeSet<String>,
    paths: BTreeMap<String, PathState>,
    /// The path that was last sent an event, so the next poll starts after it.
    last_path: Option<String>,
    /// Resyncs to deliver, the first one being delivered.
    resyncs: VecDeque<Reason>,
    resync_flight: Slot,
}

#[derive(Clone, Debug)]
struct Workload {
    limits: Limits,
    can_read: bool,
    watches: BTreeMap<String, Watch>,
    /// No delivery is attempted before this, after the workload could not be
    /// called.
    blocked_until: Option<u64>,
    /// Whether an unreachable workload has been reported since it was last
    /// reachable.
    blocked_reported: bool,
    /// The watch that was last sent an event, so the next poll starts after
    /// it.
    last_watch: Option<String>,
}

/// The file-trigger state machine for every bound workload.
#[derive(Clone, Debug)]
pub struct Engine {
    namespace: u128,
    sequence: u64,
    generations: u64,
    workloads: BTreeMap<String, Workload>,
}

fn backoff_delay(limits: &Limits, attempt: u32) -> u64 {
    let exponent = attempt.saturating_sub(1).min(32);
    limits
        .retry_backoff_ms
        .saturating_mul(1u64 << exponent)
        .min(MAX_BACKOFF_MS)
}

/// Whether `path` is one of `roots` or lies under one of them.
fn under_any(path: &str, roots: &BTreeSet<String>) -> bool {
    roots.iter().any(|root| {
        path.strip_prefix(root.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Keys in order, starting after `after` and wrapping around.
fn rotated<'a>(keys: impl Iterator<Item = &'a String>, after: Option<&str>) -> Vec<String> {
    let mut keys: Vec<String> = keys.cloned().collect();
    if let Some(after) = after {
        let start = keys.partition_point(|key| key.as_str() <= after);
        keys.rotate_left(start);
    }
    keys
}

/// An event a watch could send now.
enum Ready {
    /// Its first resync. `id` is set when this is a redelivery.
    Resync {
        reason: Reason,
        id: Option<String>,
        attempt: u32,
    },
    /// A change to `path`, describing `target`.
    Change {
        path: String,
        id: Option<String>,
        attempt: u32,
        target: Option<Fingerprint>,
    },
}

/// Find up to `budget` paths ready to be sent, in the order `paths` gives.
/// A retry whose path has changed since is dropped, so the path is sent its
/// newest state instead, once that settles.
fn ready_paths<'a>(
    paths: impl Iterator<Item = (&'a String, &'a mut PathState)>,
    now: u64,
    settled_by: u64,
    budget: usize,
    ready: &mut VecDeque<Ready>,
) {
    for (path, state) in paths {
        if ready.len() >= budget {
            return;
        }
        match &state.flight {
            Slot::InFlight { .. } => continue,
            Slot::Waiting { due, .. } if *due > now => continue,
            Slot::Waiting {
                id,
                next_attempt,
                target,
                ..
            } => {
                if state.current == *target {
                    ready.push_back(Ready::Change {
                        path: path.clone(),
                        id: Some(id.clone()),
                        attempt: *next_attempt,
                        target: *target,
                    });
                    continue;
                }
                state.flight = Slot::Idle;
            }
            Slot::Idle => {}
        }
        // Settled means a scan has confirmed the state after the settle
        // period, not only that the period has passed.
        if state.since > settled_by {
            continue;
        }
        if change_between(state.delivered, state.current).is_some() {
            ready.push_back(Ready::Change {
                path: path.clone(),
                id: None,
                attempt: 1,
                target: state.current,
            });
        }
    }
}

fn change_between(delivered: Option<Fingerprint>, current: Option<Fingerprint>) -> Option<Change> {
    match (delivered, current) {
        (None, Some(now)) => Some(Change::Created(now)),
        (Some(then), Some(now)) if then != now => Some(Change::Modified(now)),
        (Some(_), None) => Some(Change::Deleted),
        _ => None,
    }
}

impl Engine {
    /// An engine whose event IDs start with `namespace`, which should be fresh
    /// for every plugin incarnation.
    pub fn new(namespace: u128) -> Self {
        Self {
            namespace,
            sequence: 0,
            generations: 0,
            workloads: BTreeMap::new(),
        }
    }

    /// Bind or rebind a workload. Watches whose spec is unchanged keep their
    /// state; new or changed ones begin again with a `started` resync; ones
    /// the binding no longer declares are dropped.
    pub fn bind(
        &mut self,
        workload: &str,
        binding: Binding,
        can_read: bool,
        now: u64,
    ) -> BindReport {
        let mut report = BindReport::default();
        let mut old = self
            .workloads
            .remove(workload)
            .map(|w| w.watches)
            .unwrap_or_default();
        let mut watches = BTreeMap::new();
        for (name, spec) in binding.watches {
            match old.remove(&name) {
                Some(mut watch) if watch.spec == spec => {
                    watch.next_scan = watch
                        .next_scan
                        .min(now.saturating_add(binding.limits.poll_interval_ms));
                    report.kept.push(name.clone());
                    watches.insert(name, watch);
                }
                _ => {
                    self.generations += 1;
                    report.started.push(name.clone());
                    watches.insert(
                        name,
                        Watch {
                            spec,
                            generation: self.generations,
                            next_scan: now,
                            scanning: false,
                            last_scan: None,
                            baselined: false,
                            failing: false,
                            overflowing: false,
                            unreadable: BTreeSet::new(),
                            paths: BTreeMap::new(),
                            last_path: None,
                            resyncs: VecDeque::from([Reason::Started]),
                            resync_flight: Slot::Idle,
                        },
                    );
                }
            }
        }
        report.dropped = old.into_keys().collect();
        self.workloads.insert(
            workload.to_string(),
            Workload {
                limits: binding.limits,
                can_read,
                watches,
                blocked_until: None,
                blocked_reported: false,
                last_watch: None,
            },
        );
        report
    }

    /// Forget a workload and everything held for it. Returns whether it was
    /// bound.
    pub fn unbind(&mut self, workload: &str) -> bool {
        self.workloads.remove(workload).is_some()
    }

    /// The watch a `reader` call names, if the caller may read it, and its
    /// `max-entries`.
    pub fn reader_watch(
        &self,
        workload: &str,
        watch: &str,
    ) -> Result<(WatchSpec, usize), ReaderDenied> {
        let bound = self
            .workloads
            .get(workload)
            .filter(|w| w.can_read)
            .ok_or(ReaderDenied::AccessDenied)?;
        let held = bound.watches.get(watch).ok_or(ReaderDenied::UnknownWatch)?;
        Ok((held.spec.clone(), bound.limits.max_entries))
    }

    /// How long a handler call for `workload` may run.
    pub fn handler_timeout_ms(&self, workload: &str) -> Option<u64> {
        self.workloads
            .get(workload)
            .map(|bound| bound.limits.handler_timeout_ms)
    }

    /// The scans due now. Each watch has at most one scan out at a time.
    pub fn due_scans(&mut self, now: u64) -> Vec<ScanJob> {
        let mut jobs = Vec::new();
        for (workload, bound) in &mut self.workloads {
            for (name, watch) in &mut bound.watches {
                if watch.scanning || watch.next_scan > now {
                    continue;
                }
                watch.scanning = true;
                jobs.push(ScanJob {
                    workload: workload.clone(),
                    watch: name.clone(),
                    generation: watch.generation,
                    spec: watch.spec.clone(),
                    max_entries: bound.limits.max_entries,
                });
            }
        }
        jobs
    }

    /// Record what a scan found.
    pub fn observe(&mut self, job: &ScanJob, now: u64, scan: Scan) -> Observed {
        let mut observed = Observed::default();
        let Some(bound) = self.workloads.get_mut(&job.workload) else {
            return observed;
        };
        let limits = &bound.limits;
        let Some(watch) = bound
            .watches
            .get_mut(&job.watch)
            .filter(|w| w.generation == job.generation)
        else {
            return observed;
        };
        watch.scanning = false;
        watch.next_scan = now.saturating_add(limits.poll_interval_ms);
        let (files, complete, unreadable) = match scan {
            Scan::Failed(reason) => {
                if !watch.failing {
                    watch.failing = true;
                    observed.failed = Some(reason);
                }
                return observed;
            }
            Scan::Missing => (Vec::new(), true, Vec::new()),
            Scan::Listed {
                files,
                complete,
                unreadable,
            } => (files, complete, unreadable),
        };
        let unreadable: BTreeSet<String> = unreadable.into_iter().collect();
        observed.unreadable = unreadable.difference(&watch.unreadable).cloned().collect();
        observed.readable_again = watch.unreadable.difference(&unreadable).cloned().collect();
        if watch.failing {
            watch.failing = false;
            observed.recovered = true;
        }
        watch.last_scan = Some(now);

        if watch.baselined {
            let mut present = BTreeSet::new();
            for seen in files {
                let fingerprint = Some(seen.fingerprint);
                present.insert(seen.path.clone());
                match watch.paths.get_mut(&seen.path) {
                    Some(path) => {
                        if path.current != fingerprint {
                            path.current = fingerprint;
                            path.since = now;
                        }
                    }
                    None => {
                        watch.paths.insert(
                            seen.path,
                            PathState {
                                delivered: None,
                                current: fingerprint,
                                since: now,
                                flight: Slot::Idle,
                            },
                        );
                    }
                }
            }
            // An incomplete listing says nothing about what it left out.
            if complete {
                for (path, state) in &mut watch.paths {
                    if !present.contains(path)
                        && state.current.is_some()
                        && !under_any(path, &unreadable)
                    {
                        state.current = None;
                        state.since = now;
                    }
                }
            }
        } else {
            watch.baselined = true;
            for seen in files {
                let fingerprint = Some(seen.fingerprint);
                watch.paths.insert(
                    seen.path,
                    PathState {
                        delivered: match limits.initial {
                            Initial::None => fingerprint,
                            Initial::Existing => None,
                        },
                        current: fingerprint,
                        since: now,
                        flight: Slot::Idle,
                    },
                );
            }
        }

        if complete {
            watch.overflowing = false;
        } else if !watch.overflowing {
            watch.overflowing = true;
            observed.overflowed = true;
            if !watch.resyncs.contains(&Reason::Overflow) {
                watch.resyncs.push_back(Reason::Overflow);
            }
        }
        watch.unreadable = unreadable;
        watch.paths.retain(|_, state| !state.idle_and_absent());
        observed
    }

    /// The handler calls to make now: resyncs first, then changes that have
    /// settled, within each workload's `max-in-flight`.
    pub fn poll(&mut self, now: u64) -> Vec<Dispatch> {
        let mut out = Vec::new();
        let workloads: Vec<String> = self.workloads.keys().cloned().collect();
        for workload in workloads {
            self.poll_workload(&workload, now, &mut out);
        }
        out
    }

    /// Send a workload what it can be sent now. Watches take turns, one event
    /// each, starting after the watch served last, and each watch's paths
    /// start after the path served last, so a busy watch or a busy corner of
    /// one cannot keep the rest waiting.
    fn poll_workload(&mut self, workload: &str, now: u64, out: &mut Vec<Dispatch>) {
        let namespace = self.namespace;
        let mut sequence = self.sequence;
        let mut next_id = || {
            sequence += 1;
            format!("{namespace:032x}-{sequence:016x}")
        };
        let bound = self
            .workloads
            .get_mut(workload)
            .expect("polling a bound workload");
        if bound.blocked_until.is_some_and(|until| until > now) {
            return;
        }
        bound.blocked_until = None;
        let limits = bound.limits.clone();
        let mut in_flight = bound
            .watches
            .values()
            .map(|watch| {
                let flying = |flight: &Slot| matches!(flight, Slot::InFlight { .. });
                usize::from(flying(&watch.resync_flight))
                    + watch.paths.values().filter(|p| flying(&p.flight)).count()
            })
            .sum::<usize>();
        let budget = limits.max_in_flight.saturating_sub(in_flight);
        if budget == 0 {
            return;
        }

        let mut queues: Vec<(String, VecDeque<Ready>)> = Vec::new();
        for name in rotated(bound.watches.keys(), bound.last_watch.as_deref()) {
            let watch = bound.watches.get_mut(&name).expect("a listed watch");
            if !watch.baselined {
                continue;
            }
            let mut ready = VecDeque::new();
            if let Some(reason) = watch.resyncs.front().copied() {
                match &watch.resync_flight {
                    Slot::Idle => ready.push_back(Ready::Resync {
                        reason,
                        id: None,
                        attempt: 1,
                    }),
                    Slot::Waiting {
                        id,
                        next_attempt,
                        due,
                        ..
                    } if *due <= now => ready.push_back(Ready::Resync {
                        reason,
                        id: Some(id.clone()),
                        attempt: *next_attempt,
                    }),
                    _ => {}
                }
            }
            // Changes wait until the workload has answered `started`.
            if !watch.resyncs.contains(&Reason::Started)
                && let Some(last_scan) = watch.last_scan
                && let Some(settled_by) = last_scan.checked_sub(limits.settle_ms)
            {
                match watch.last_path.clone() {
                    Some(after) => {
                        let later = watch.paths.range_mut::<str, _>((
                            Bound::Excluded(after.as_str()),
                            Bound::Unbounded,
                        ));
                        ready_paths(later, now, settled_by, budget, &mut ready);
                        let earlier = watch.paths.range_mut::<str, _>((
                            Bound::Unbounded,
                            Bound::Included(after.as_str()),
                        ));
                        ready_paths(earlier, now, settled_by, budget, &mut ready);
                    }
                    None => {
                        ready_paths(watch.paths.iter_mut(), now, settled_by, budget, &mut ready)
                    }
                }
            }
            if !ready.is_empty() {
                queues.push((name, ready));
            }
        }

        let mut turn = 0;
        while in_flight < limits.max_in_flight && !queues.is_empty() {
            let (name, next, drained) = {
                let (name, ready) = &mut queues[turn];
                let next = ready
                    .pop_front()
                    .expect("queues hold only non-empty watches");
                (name.clone(), next, ready.is_empty())
            };
            let watch = bound.watches.get_mut(&name).expect("a queued watch");
            let (id, attempt, body) = match next {
                Ready::Resync {
                    reason,
                    id,
                    attempt,
                } => {
                    let id = id.unwrap_or_else(&mut next_id);
                    watch.resync_flight = Slot::InFlight {
                        id: id.clone(),
                        attempt,
                        target: None,
                    };
                    (id, attempt, Body::Resync(reason))
                }
                Ready::Change {
                    path,
                    id,
                    attempt,
                    target,
                } => {
                    let state = watch.paths.get_mut(&path).expect("a ready path");
                    let change = change_between(state.delivered, target)
                        .expect("a ready path has a change to send");
                    let id = id.unwrap_or_else(&mut next_id);
                    state.flight = Slot::InFlight {
                        id: id.clone(),
                        attempt,
                        target,
                    };
                    watch.last_path = Some(path.clone());
                    (id, attempt, Body::Change { path, change })
                }
            };
            out.push(Dispatch {
                workload: workload.to_string(),
                watch: name.clone(),
                generation: watch.generation,
                id,
                attempt,
                body,
            });
            bound.last_watch = Some(name);
            in_flight += 1;
            if drained {
                queues.remove(turn);
            } else {
                turn += 1;
            }
            if turn >= queues.len() {
                turn = 0;
            }
        }
        for watch in bound.watches.values_mut() {
            watch.paths.retain(|_, state| !state.idle_and_absent());
        }
        self.sequence = sequence;
    }

    /// Record how a handler call ended.
    pub fn complete(&mut self, dispatch: &Dispatch, outcome: Outcome, now: u64) -> Completion {
        let Some(bound) = self.workloads.get_mut(&dispatch.workload) else {
            return Completion::Stale;
        };
        let limits = bound.limits.clone();
        let Some(watch) = bound
            .watches
            .get_mut(&dispatch.watch)
            .filter(|w| w.generation == dispatch.generation)
        else {
            return Completion::Stale;
        };
        let flight = match &dispatch.body {
            Body::Resync(_) => &mut watch.resync_flight,
            Body::Change { path, .. } => match watch.paths.get_mut(path) {
                Some(state) => &mut state.flight,
                None => return Completion::Stale,
            },
        };
        let target = match flight {
            Slot::InFlight { id, target, .. } if *id == dispatch.id => *target,
            _ => return Completion::Stale,
        };

        let completion = match outcome {
            Outcome::Handled | Outcome::Failed => Completion::Done,
            Outcome::Retry | Outcome::TimedOut if dispatch.attempt >= limits.retry_max_attempts => {
                Completion::Exhausted
            }
            Outcome::Retry | Outcome::TimedOut => {
                let delay = backoff_delay(&limits, dispatch.attempt);
                *flight = Slot::Waiting {
                    id: dispatch.id.clone(),
                    next_attempt: dispatch.attempt + 1,
                    target,
                    due: now.saturating_add(delay),
                };
                Completion::RetryIn(delay)
            }
            Outcome::Undeliverable => {
                // Not an attempt: nothing was asked, so the same attempt is
                // made again once the workload may be reachable.
                *flight = Slot::Waiting {
                    id: dispatch.id.clone(),
                    next_attempt: dispatch.attempt,
                    target,
                    due: now.saturating_add(limits.poll_interval_ms),
                };
                Completion::Blocked { first: false }
            }
        };
        if matches!(completion, Completion::Done | Completion::Exhausted) {
            *flight = Slot::Idle;
            match &dispatch.body {
                Body::Resync(_) => {
                    watch.resyncs.pop_front();
                }
                Body::Change { path, .. } => {
                    if let Some(state) = watch.paths.get_mut(path) {
                        state.delivered = target;
                        if state.idle_and_absent() {
                            watch.paths.remove(path);
                        }
                    }
                }
            }
        }

        if outcome == Outcome::Undeliverable {
            bound.blocked_until = Some(now.saturating_add(limits.poll_interval_ms));
            let first = !bound.blocked_reported;
            bound.blocked_reported = true;
            return Completion::Blocked { first };
        }
        bound.blocked_reported = false;
        completion
    }

    /// Milliseconds until the engine next has work: a scan, a retry or the end
    /// of a block. `None` when nothing is bound.
    pub fn next_wake(&self, now: u64) -> Option<u64> {
        let mut next: Option<u64> = None;
        let mut consider = |at: u64| next = Some(next.map_or(at, |n| n.min(at)));
        for bound in self.workloads.values() {
            if let Some(until) = bound.blocked_until {
                consider(until);
            }
            for watch in bound.watches.values() {
                if !watch.scanning {
                    consider(watch.next_scan);
                }
                let waits = std::iter::once(&watch.resync_flight)
                    .chain(watch.paths.values().map(|p| &p.flight));
                for flight in waits {
                    if let Slot::Waiting { due, .. } = flight {
                        consider(*due);
                    }
                }
            }
        }
        next.map(|at| at.saturating_sub(now))
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
