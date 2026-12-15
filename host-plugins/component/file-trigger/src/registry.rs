//! Per-workload watch tables: the plugin's state, kept apart by workload
//! identity. Pure (no clock, no I/O, no bindings), so it unit-tests natively;
//! `plugin.rs` is the glue that feeds it listings, hashes and handler results.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::{Action, Engine, FileEvent, FileStat, Outcome};
use crate::spec::{self, Spec};
use crate::state;

/// One watch a workload holds: declared in its binding or registered at run
/// time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchView {
    pub name: String,
    /// Normalized folder, relative; `.` is the granted folder itself.
    pub path: String,
    pub patterns: Vec<String>,
    pub declared: bool,
}

/// Why a register or unregister was refused. `NoHandler` is not here: only the
/// plugin can see which workloads export `handler`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    InvalidName(String),
    InvalidSpec(String),
    AccessDenied,
    LimitExceeded,
}

/// The folders one workload's poll must list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollPlan {
    pub workload: String,
    /// `(watch name, folder)` pairs.
    pub watches: Vec<(String, String)>,
}

#[derive(Debug)]
struct Tenant {
    spec: Spec,
    engine: Engine,
    watches: BTreeMap<String, WatchView>,
    can_register: bool,
    next_poll_ms: u64,
    /// Watches whose folder could not be listed at the last poll.
    unreadable: BTreeSet<String>,
    /// Watches whose saved state has been loaded (or given up on).
    state_loaded: BTreeSet<String>,
    /// Watches with a delivery since their state was last saved.
    state_dirty: BTreeSet<String>,
    /// Watches whose state load or save failure has been logged.
    state_warned: BTreeSet<String>,
}

/// All bound workloads.
#[derive(Debug, Default)]
pub struct Registry {
    tenants: BTreeMap<String, Tenant>,
}

/// Join a watch folder and an entry path into the path handed to `source.read`.
pub fn fs_path(folder: &str, path: &str) -> String {
    if folder == "." {
        path.to_string()
    } else {
        format!("{folder}/{path}")
    }
}

impl Registry {
    pub const fn new() -> Registry {
        Registry {
            tenants: BTreeMap::new(),
        }
    }

    /// Bind (or rebind, replacing everything held) a workload. Its first poll
    /// is due immediately.
    pub fn bind(&mut self, workload: &str, spec: Spec, can_register: bool, now_ms: u64) {
        let watches = spec
            .watches
            .iter()
            .map(|w| {
                let view = WatchView {
                    name: w.name.clone(),
                    path: w.path.clone(),
                    patterns: w.patterns.clone(),
                    declared: true,
                };
                (w.name.clone(), view)
            })
            .collect();
        let engine = Engine::new(&spec);
        let tenant = Tenant {
            spec,
            engine,
            watches,
            can_register,
            next_poll_ms: now_ms,
            unreadable: BTreeSet::new(),
            state_loaded: BTreeSet::new(),
            state_dirty: BTreeSet::new(),
            state_warned: BTreeSet::new(),
        };
        self.tenants.insert(workload.to_string(), tenant);
    }

    /// Drop a workload and everything it held. `true` if it was bound.
    pub fn unbind(&mut self, workload: &str) -> bool {
        self.tenants.remove(workload).is_some()
    }

    pub fn is_bound(&self, workload: &str) -> bool {
        self.tenants.contains_key(workload)
    }

    pub fn bound_count(&self) -> usize {
        self.tenants.len()
    }

    /// Register a watch. `Ok(true)` if something changed, `Ok(false)` for an
    /// identical registration (the watch keeps its state).
    pub fn register(
        &mut self,
        workload: &str,
        name: &str,
        raw_path: &str,
        patterns: &[String],
        now_ms: u64,
    ) -> Result<bool, RegisterError> {
        spec::validate_watch_name(name).map_err(RegisterError::InvalidName)?;
        let path = spec::normalize_watch_path(raw_path).map_err(RegisterError::InvalidSpec)?;
        let mut checked: Vec<String> = Vec::new();
        for pattern in patterns {
            let pattern = pattern.trim();
            spec::validate_pattern(pattern).map_err(RegisterError::InvalidSpec)?;
            if !checked.iter().any(|p| p == pattern) {
                checked.push(pattern.to_string());
            }
        }
        if checked.is_empty() {
            checked = spec::default_patterns();
        }
        let tenant = self
            .tenants
            .get_mut(workload)
            .ok_or(RegisterError::AccessDenied)?;
        if !tenant.can_register {
            return Err(RegisterError::AccessDenied);
        }
        match tenant.watches.get(name) {
            Some(held) if held.declared => return Err(RegisterError::AccessDenied),
            Some(held) if held.path == path && held.patterns == checked => return Ok(false),
            Some(_) => {}
            None => {
                let registered = tenant.watches.values().filter(|w| !w.declared).count();
                let limit = usize::try_from(tenant.spec.max_registrations).unwrap_or(usize::MAX);
                if registered >= limit {
                    return Err(RegisterError::LimitExceeded);
                }
            }
        }
        // A replaced watch starts again: new folder or patterns, new state.
        tenant.engine.remove_watch(name);
        tenant.engine.add_watch(name, checked.clone());
        tenant.unreadable.remove(name);
        tenant.state_loaded.remove(name);
        tenant.state_dirty.remove(name);
        tenant.watches.insert(
            name.to_string(),
            WatchView {
                name: name.to_string(),
                path,
                patterns: checked,
                declared: false,
            },
        );
        tenant.next_poll_ms = tenant.next_poll_ms.min(now_ms);
        Ok(true)
    }

    /// Remove a registered watch. `Ok(true)` if it existed; absent (or an
    /// unbound workload) is `Ok(false)`; a declared watch is `AccessDenied`.
    pub fn unregister(&mut self, workload: &str, name: &str) -> Result<bool, RegisterError> {
        let Some(tenant) = self.tenants.get_mut(workload) else {
            return Ok(false);
        };
        match tenant.watches.get(name) {
            None => Ok(false),
            Some(held) if held.declared => Err(RegisterError::AccessDenied),
            Some(_) => {
                tenant.watches.remove(name);
                tenant.engine.remove_watch(name);
                tenant.unreadable.remove(name);
                tenant.state_loaded.remove(name);
                tenant.state_dirty.remove(name);
                tenant.state_warned.remove(name);
                Ok(true)
            }
        }
    }

    /// The workload's declared and registered watches, sorted by name.
    pub fn list(&self, workload: &str) -> Vec<WatchView> {
        self.tenants
            .get(workload)
            .map_or_else(Vec::new, |t| t.watches.values().cloned().collect())
    }

    /// Workloads whose poll is due at `now_ms`. Each is rescheduled one
    /// `poll-interval` on, so a slow poll never queues a second one behind it.
    pub fn due(&mut self, now_ms: u64) -> Vec<PollPlan> {
        let mut plans = Vec::new();
        for (workload, tenant) in &mut self.tenants {
            if tenant.next_poll_ms > now_ms {
                continue;
            }
            tenant.next_poll_ms = now_ms.saturating_add(tenant.spec.poll_interval_ms);
            let watches: Vec<(String, String)> = tenant
                .watches
                .values()
                .map(|w| (w.name.clone(), w.path.clone()))
                .collect();
            if !watches.is_empty() {
                plans.push(PollPlan {
                    workload: workload.clone(),
                    watches,
                });
            }
        }
        plans
    }

    /// Milliseconds until the next poll is due (0 if overdue), or `None` when
    /// nothing is bound.
    pub fn next_wake_ms(&self, now_ms: u64) -> Option<u64> {
        self.tenants
            .values()
            .map(|t| t.next_poll_ms.saturating_sub(now_ms))
            .min()
    }

    /// Feed the engine one workload's listings. `failed` names watches whose
    /// folder could not be listed (left untouched). Returns the actions and the
    /// watches that have just become unreadable (for a single log line each).
    pub fn tick(
        &mut self,
        workload: &str,
        now_ms: u64,
        listed: &[(String, Vec<FileStat>)],
        failed: &[String],
    ) -> (Vec<Action>, Vec<String>) {
        let Some(tenant) = self.tenants.get_mut(workload) else {
            return (Vec::new(), Vec::new());
        };
        for (name, _) in listed {
            tenant.unreadable.remove(name);
        }
        let mut newly_failed = Vec::new();
        for name in failed {
            if tenant.unreadable.insert(name.clone()) {
                newly_failed.push(name.clone());
            }
        }
        (tenant.engine.tick(now_ms, listed), newly_failed)
    }

    /// The folder of `watch`, if the workload still holds it.
    pub fn folder_of(&self, workload: &str, watch: &str) -> Option<String> {
        self.tenants
            .get(workload)?
            .watches
            .get(watch)
            .map(|w| w.path.clone())
    }

    /// A hash is ready: the event to deliver, if any.
    pub fn on_hashed(
        &mut self,
        workload: &str,
        watch: &str,
        path: &str,
        hash: &str,
    ) -> Option<FileEvent> {
        match self
            .tenants
            .get_mut(workload)?
            .engine
            .on_hashed(watch, path, hash)?
        {
            Action::Deliver(event) => Some(event),
            Action::Hash(_) => None,
        }
    }

    pub fn on_hash_failed(&mut self, workload: &str, watch: &str, path: &str) {
        if let Some(tenant) = self.tenants.get_mut(workload) {
            tenant.engine.on_hash_failed(watch, path);
        }
    }

    pub fn on_result(
        &mut self,
        workload: &str,
        watch: &str,
        path: &str,
        outcome: Outcome,
        now_ms: u64,
    ) {
        if let Some(tenant) = self.tenants.get_mut(workload) {
            tenant.engine.on_result(watch, path, outcome, now_ms);
            if outcome == Outcome::Ok {
                tenant.state_dirty.insert(watch.to_string());
            }
        }
    }

    /// Does `watch` still need its saved state loaded (its first poll)?
    pub fn needs_state_load(&self, workload: &str, watch: &str) -> bool {
        self.tenants
            .get(workload)
            .is_some_and(|t| t.watches.contains_key(watch) && !t.state_loaded.contains(watch))
    }

    /// Feed the hashes of a loaded record (oldest first) to the engine and mark
    /// the watch loaded. Pass an empty list when there was no state or loading
    /// failed: the watch is not asked again.
    pub fn state_loaded(&mut self, workload: &str, watch: &str, hashes: &[String]) {
        let Some(tenant) = self.tenants.get_mut(workload) else {
            return;
        };
        tenant.state_loaded.insert(watch.to_string());
        for hash in hashes {
            tenant.engine.mark_processed(watch, hash);
        }
    }

    /// The record to save for `watch`, if a delivery succeeded since the last
    /// one. The watch counts as clean from here; call [`Registry::state_dirty`]
    /// if the save fails.
    pub fn take_state_to_save(&mut self, workload: &str, watch: &str) -> Option<Vec<u8>> {
        let tenant = self.tenants.get_mut(workload)?;
        if !tenant.state_loaded.contains(watch) || !tenant.state_dirty.remove(watch) {
            return None;
        }
        Some(state::encode(&tenant.engine.handled_in_order(watch)))
    }

    /// Mark `watch` as having unsaved state again, after a failed save.
    pub fn state_dirty(&mut self, workload: &str, watch: &str) {
        if let Some(tenant) = self.tenants.get_mut(workload) {
            tenant.state_dirty.insert(watch.to_string());
        }
    }

    /// `true` the first time it is called for `watch` since the watch was
    /// bound: used to log a state failure once per watch.
    pub fn first_state_warning(&mut self, workload: &str, watch: &str) -> bool {
        self.tenants
            .get_mut(workload)
            .is_some_and(|t| t.state_warned.insert(watch.to_string()))
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
