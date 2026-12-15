//! WIT bindings around the pure [`Registry`] and the file system helpers.
//!
//! The host keeps one plugin store for watcher calls, workload lifecycle hooks
//! and the `wasi:cli/run` loop below. Watcher calls and hooks change the
//! registry and wake the loop; the loop lists folders, hashes files and calls
//! each workload's `handler`.
//!
//! Every log line carries workload ids, watch names and paths relative to the
//! watched folder; the plugin never prints a host path.

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "host-plugin", generate_all });
}

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::pending;
use std::thread::LocalKey;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::future::LocalBoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _, pin_mut, select};

// `types` is bound twice, because the world both exports it (for `watcher`)
// and imports it (for `handler`). What the plugin serves uses the exported
// copy; the event it hands a workload uses the imported one.
use bindings::cosmonic::watch::handler::{self, HandlerError};
use bindings::cosmonic::watch::source::{self, SourceError};
use bindings::cosmonic::watch::types::FileEvent as WireEvent;
use bindings::exports::cosmonic::watch::types::{Registration, WatchError, WatchSpec};
use bindings::exports::cosmonic::watch::watcher::Guest as WatcherGuest;
use bindings::exports::wasi::cli::run::Guest as RunGuest;
use bindings::exports::wasmcloud::host::workload_lifecycle::{
    Guest as LifecycleGuest, WorkloadInfo,
};
use bindings::wasi::clocks::monotonic_clock;
use bindings::wasmcloud::host::identity;
use bindings::wasmcloud::host::workload_call::{self, Target};

use crate::engine::{Action, FileEvent, FileStat, HashRequest, Outcome};
use crate::fsio::{self, HashJob, NO_SOURCE, RawEntry};
use crate::registry::{PollPlan, RegisterError, Registry, fs_path};
use crate::spec::Spec;
use crate::state;

/// The handler interface name used by `workload-call`.
const HANDLER: &str = "cosmonic:watch/handler@0.1.0";

/// The source interface name used by `workload-call`.
const SOURCE: &str = "cosmonic:watch/source@0.1.0";

/// Minimum loop sleep in nanoseconds, preventing rounding errors from causing a
/// busy loop.
const MIN_SLEEP: u64 = 1_000_000;

/// Pause between hash chunks, and between checks for a free slot, in
/// nanoseconds. It is what lets other workloads' calls run during a big file.
const PAUSE_NS: u64 = 1_000_000;

/// Files hashed at once across all workloads (each holds a 64 KiB chunk).
const MAX_HASHING: usize = 4;

/// Handler calls in flight at once across all workloads.
const MAX_DELIVERING: usize = 16;

/// The longest line the plugin writes to its log, in characters.
const MAX_LOG_LINE: usize = 512;

thread_local! {
    static REGISTRY: RefCell<Registry> = const { RefCell::new(Registry::new()) };
    /// Wake channel for watcher calls and lifecycle hooks, with its receiver
    /// owned by the loop.
    static WAKE: (UnboundedSender<()>, RefCell<Option<UnboundedReceiver<()>>>) = {
        let (tx, rx) = unbounded();
        (tx, RefCell::new(Some(rx)))
    };
    /// Whether a wake is pending, coalescing changes until the loop handles them.
    static WAKE_QUEUED: Cell<bool> = const { Cell::new(false) };
    static HASHING: Cell<usize> = const { Cell::new(0) };
    static DELIVERING: Cell<usize> = const { Cell::new(0) };
    /// Workloads whose folders are being listed right now, so a slow `source`
    /// is never asked for a second listing behind the first.
    static POLLING: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    /// Tasks started by other tasks, picked up by the loop on its next wake.
    static SPAWNED: RefCell<Vec<LocalBoxFuture<'static, ()>>> =
        const { RefCell::new(Vec::new()) };
}

/// Milliseconds on the monotonic clock.
fn now_ms() -> u64 {
    monotonic_clock::now() / 1_000_000
}

/// Wake the loop to recompute deadlines after watches change.
fn wake() {
    if WAKE_QUEUED.replace(true) {
        return;
    }
    WAKE.with(|(tx, _)| {
        // Fails only if the loop has ended, and then there is nothing to wake.
        let _ = tx.unbounded_send(());
    });
}

/// Write a log line with control characters replaced and length capped, so
/// workload-supplied text cannot forge or flood the log.
fn log(message: impl AsRef<str>) {
    let line: String = message
        .as_ref()
        .chars()
        .take(MAX_LOG_LINE)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    eprintln!("file-trigger: {line}");
}

/// Whether any component in `workload` exports `interface`.
fn exports(workload: &str, interface: &str) -> bool {
    workload_call::callable()
        .into_iter()
        .any(|(id, interfaces)| id == workload && interfaces.iter().any(|i| i == interface))
}

/// Why a call to the workload's `source` did not give an answer.
enum SourceFail {
    /// The workload's `source` said `access-denied`.
    Denied,
    /// The workload cannot be called yet (it is still starting, or stopping).
    /// Nothing was asked, so nothing was learned: try again at the next poll.
    Unreachable,
    /// Anything else, as diagnostic text with no host path of ours in it.
    Other(String),
}

impl SourceFail {
    fn text(&self) -> String {
        match self {
            SourceFail::Denied => "access denied".to_string(),
            SourceFail::Unreachable => "workload cannot be called".to_string(),
            SourceFail::Other(text) => text.clone(),
        }
    }
}

fn from_source(err: SourceError) -> SourceFail {
    match err {
        SourceError::NotFound => SourceFail::Other("not found".to_string()),
        SourceError::AccessDenied => SourceFail::Denied,
        SourceError::Other(text) => SourceFail::Other(text),
    }
}

/// Call `source.list`. The target is opened and the call started without an
/// intervening `await`, as for `handler`, so another task's handle cannot
/// change the route.
async fn source_list(workload: &str, watch: &str, dir: &str) -> Result<Vec<RawEntry>, SourceFail> {
    let Some(target) = Target::open(workload, SOURCE) else {
        return Err(SourceFail::Unreachable);
    };
    let result = source::list(watch.to_string(), dir.to_string()).await;
    drop(target);
    let entries = result.map_err(from_source)?;
    Ok(entries
        .into_iter()
        .map(|e| RawEntry {
            name: e.name,
            size: e.size,
            modified_ns: e.modified_ns,
            is_dir: e.is_dir,
        })
        .collect())
}

/// Call `source.read`.
async fn source_read(
    workload: &str,
    watch: &str,
    path: &str,
    offset: u64,
) -> Result<Vec<u8>, SourceFail> {
    let Some(target) = Target::open(workload, SOURCE) else {
        return Err(SourceFail::Unreachable);
    };
    let result = source::read(
        watch.to_string(),
        path.to_string(),
        offset,
        fsio::chunk_len(),
    )
    .await;
    drop(target);
    result.map_err(from_source)
}

/// Call `source.load-state`.
async fn source_load_state(workload: &str, watch: &str) -> Result<Option<Vec<u8>>, SourceFail> {
    let Some(target) = Target::open(workload, SOURCE) else {
        return Err(SourceFail::Unreachable);
    };
    let result = source::load_state(watch.to_string()).await;
    drop(target);
    result.map_err(from_source)
}

/// Call `source.save-state`.
async fn source_save_state(workload: &str, watch: &str, state: Vec<u8>) -> Result<(), SourceFail> {
    let Some(target) = Target::open(workload, SOURCE) else {
        return Err(SourceFail::Unreachable);
    };
    let result = source::save_state(watch.to_string(), state).await;
    drop(target);
    result.map_err(from_source)
}

fn to_watch_error(err: RegisterError) -> WatchError {
    match err {
        RegisterError::InvalidName(detail) => WatchError::InvalidName(detail),
        RegisterError::InvalidSpec(detail) => WatchError::InvalidSpec(detail),
        RegisterError::AccessDenied => WatchError::AccessDenied,
        RegisterError::LimitExceeded => WatchError::LimitExceeded,
    }
}

struct Plugin;

impl WatcherGuest for Plugin {
    async fn register(name: String, spec: WatchSpec) -> Result<(), WatchError> {
        let workload = identity::get_workload_id();
        if !exports(&workload, HANDLER) {
            return Err(WatchError::NoHandler);
        }
        if !exports(&workload, SOURCE) {
            return Err(WatchError::Other(NO_SOURCE.to_string()));
        }
        let changed = REGISTRY
            .with_borrow_mut(|r| r.register(&workload, &name, &spec.path, &spec.patterns, now_ms()))
            .map_err(to_watch_error)?;
        // Unchanged registrations do not wake the loop or add log noise.
        if changed {
            log(format!("workload {workload} registered watch '{name}'"));
            wake();
        }
        Ok(())
    }

    async fn unregister(name: String) -> Result<(), WatchError> {
        let workload = identity::get_workload_id();
        let removed = REGISTRY
            .with_borrow_mut(|r| r.unregister(&workload, &name))
            .map_err(to_watch_error)?;
        if removed {
            log(format!("workload {workload} unregistered watch '{name}'"));
            wake();
        }
        Ok(())
    }

    async fn list() -> Result<Vec<Registration>, WatchError> {
        let workload = identity::get_workload_id();
        let held = REGISTRY.with_borrow(|r| r.list(&workload));
        Ok(held
            .into_iter()
            .map(|view| Registration {
                name: view.name,
                spec: WatchSpec {
                    path: view.path,
                    patterns: view.patterns,
                },
                declared: view.declared,
            })
            .collect())
    }
}

impl LifecycleGuest for Plugin {
    /// Parse declared watches from the binding, failing deployment on invalid
    /// configuration.
    async fn on_workload_bind(workload: WorkloadInfo) -> Result<(), String> {
        let ours = || {
            workload
                .interfaces
                .iter()
                .filter(|binding| binding.namespace == "cosmonic" && binding.package == "watch")
        };
        let config: Vec<(String, String)> = ours()
            .flat_map(|binding| binding.config.iter().cloned())
            .collect();
        let spec = Spec::from_config(&config).map_err(|err| {
            format!(
                "cosmonic:watch binding of workload '{}': {err}",
                workload.name
            )
        })?;
        let grants =
            |interface: &str| ours().any(|b| b.interfaces.iter().any(|name| name == interface));
        let can_register = grants("watcher");
        if !grants("handler") && (can_register || !spec.watches.is_empty()) {
            // Without `handler` the host routes no call from this plugin to the
            // workload, so every event would be lost, forever and quietly.
            // Refusing the bind is how the mistake gets seen.
            return Err(format!(
                "cosmonic:watch binding of workload '{}': no entry lists the `handler` \
                 interface, so its events could never be delivered",
                workload.name
            ));
        }
        let declared: Vec<String> = spec
            .watches
            .iter()
            .map(|w| format!("'{}' in '{}'", w.name, w.path))
            .collect();
        log(format!(
            "bound workload {} ({}): {}{}",
            workload.id,
            workload.name,
            if declared.is_empty() {
                "no declared watches".to_string()
            } else {
                declared.join(", ")
            },
            if can_register {
                "; may register its own"
            } else {
                ""
            },
        ));
        REGISTRY.with_borrow_mut(|r| r.bind(&workload.id, spec, can_register, now_ms()));
        wake();
        Ok(())
    }

    async fn on_workload_unbind(id: String) {
        let was_bound = REGISTRY.with_borrow_mut(|r| r.unbind(&id));
        if was_bound {
            log(format!("unbound workload {id}"));
        }
        wake();
    }
}

/// A claim on one of a limited number of slots, released on drop.
struct Permit(&'static LocalKey<Cell<usize>>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// Wait for a free slot. The engine has already marked the file as hashing or
/// in flight, so waiting here only delays the work.
async fn acquire(slots: &'static LocalKey<Cell<usize>>, limit: usize) -> Permit {
    loop {
        if slots.get() < limit {
            slots.set(slots.get() + 1);
            return Permit(slots);
        }
        monotonic_clock::wait_for(PAUSE_NS).await;
    }
}

/// List every folder of one workload's due poll and feed the engine.
async fn poll(plan: &PollPlan, now: u64) -> Vec<(String, Action)> {
    let mut listed: Vec<(String, Vec<FileStat>)> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut reasons: Vec<(String, String)> = Vec::new();
    for (watch, folder) in &plan.watches {
        // No listing before the saved state is in: `startup-scan` would treat
        // every handled file as new. Skipped watches are polled again next time.
        if !load_state(&plan.workload, watch).await {
            continue;
        }
        match source_list(&plan.workload, watch, folder).await {
            Ok(entries) => listed.push((watch.clone(), fsio::to_stats(entries))),
            Err(fail) => {
                failed.push(watch.clone());
                reasons.push((watch.clone(), fail.text()));
            }
        }
    }
    let (actions, newly_failed) =
        REGISTRY.with_borrow_mut(|r| r.tick(&plan.workload, now, &listed, &failed));
    for watch in newly_failed {
        let reason = reasons
            .iter()
            .find(|(w, _)| *w == watch)
            .map(|(_, r)| r.as_str());
        log(format!(
            "workload {} watch '{watch}': folder cannot be listed ({})",
            plan.workload,
            reason.unwrap_or("unknown")
        ));
    }
    for (watch, _) in &plan.watches {
        save_state(&plan.workload, watch).await;
    }
    actions
        .into_iter()
        .map(|action| (plan.workload.clone(), action))
        .collect()
}

/// Log a state failure, once per watch.
fn warn_state(workload: &str, watch: &str, what: &str, reason: &str) {
    if REGISTRY.with_borrow_mut(|r| r.first_state_warning(workload, watch)) {
        log(format!(
            "workload {workload} watch '{watch}': cannot {what} saved state ({reason}); \
             going on without it"
        ));
    }
}

/// On a watch's first poll, load the handled hashes the workload kept and feed
/// them to the engine, before `startup-scan` decides anything. Returns whether
/// the watch may be listed now.
///
/// A workload that cannot be called yet (the first poll can come while it is
/// still starting) is asked again at the next poll; found by
/// the restart acceptance check. An error answered by the workload's `source` is
/// logged once and not fatal: the watch starts with no history.
async fn load_state(workload: &str, watch: &str) -> bool {
    if !REGISTRY.with_borrow(|r| r.needs_state_load(workload, watch)) {
        return true;
    }
    let hashes = match source_load_state(workload, watch).await {
        Ok(Some(bytes)) => state::decode(&bytes),
        Ok(None) => Vec::new(),
        Err(SourceFail::Unreachable) => return false,
        Err(fail) => {
            warn_state(workload, watch, "load", &fail.text());
            Vec::new()
        }
    };
    REGISTRY.with_borrow_mut(|r| r.state_loaded(workload, watch, &hashes));
    true
}

/// Save the handled hashes if a delivery succeeded since the last save. A
/// failure is logged once and not fatal: the watch stays dirty and is saved
/// again at a later poll.
async fn save_state(workload: &str, watch: &str) {
    let Some(bytes) = REGISTRY.with_borrow_mut(|r| r.take_state_to_save(workload, watch)) else {
        return;
    };
    if let Err(fail) = source_save_state(workload, watch, bytes).await {
        REGISTRY.with_borrow_mut(|r| r.state_dirty(workload, watch));
        warn_state(workload, watch, "save", &fail.text());
    }
}

/// Hash one file, a chunk at a time with a pause between chunks.
async fn hash(workload: &str, req: &HashRequest) -> Result<String, String> {
    let folder = REGISTRY
        .with_borrow(|r| r.folder_of(workload, &req.watch))
        .ok_or_else(|| "watch was removed".to_string())?;
    let _permit = acquire(&HASHING, MAX_HASHING).await;
    let path = fs_path(&folder, &req.path);
    let mut job = HashJob::new(req.size);
    loop {
        let chunk = source_read(workload, &req.watch, &path, job.offset())
            .await
            .map_err(|fail| fail.text())?;
        if let Some(id) = job.feed(&chunk)? {
            return Ok(id);
        }
        monotonic_clock::wait_for(PAUSE_NS).await;
    }
}

/// Hash a settled file, then deliver it unless its content was already handled.
async fn hash_and_deliver(workload: String, req: HashRequest) {
    let event = match hash(&workload, &req).await {
        Ok(id) => REGISTRY.with_borrow_mut(|r| r.on_hashed(&workload, &req.watch, &req.path, &id)),
        Err(reason) => {
            REGISTRY.with_borrow_mut(|r| r.on_hash_failed(&workload, &req.watch, &req.path));
            log(format!(
                "workload {workload} watch '{}': could not hash '{}' ({reason})",
                req.watch, req.path
            ));
            None
        }
    };
    if let Some(event) = event {
        deliver(workload, event).await;
    }
}

/// Call the workload's `handler.on-file` and report the result to the engine.
async fn deliver(workload: String, event: FileEvent) {
    let _permit = acquire(&DELIVERING, MAX_DELIVERING).await;
    let wire = WireEvent {
        id: event.id.clone(),
        watch: event.watch.clone(),
        path: event.path.clone(),
        size: event.size,
        attempt: event.attempt,
        missed: event.missed,
    };
    // Opening the target and starting its call without an intervening `await`
    // prevents another delivery's task-scoped handle from changing the route.
    let (outcome, detail) = match Target::open(&workload, HANDLER) {
        // Bound but not running: still deploying, stopped, or redeployed.
        None => (
            Outcome::Retry,
            Some("workload cannot be called".to_string()),
        ),
        Some(target) => {
            let result = handler::on_file(wire).await;
            drop(target);
            match result {
                Ok(()) => (Outcome::Ok, None),
                Err(HandlerError::Retry(detail)) => (Outcome::Retry, Some(detail)),
                Err(HandlerError::Failed(detail) | HandlerError::Other(detail)) => {
                    (Outcome::Failed, Some(detail))
                }
            }
        }
    };
    REGISTRY.with_borrow_mut(|r| {
        r.on_result(&workload, &event.watch, &event.path, outcome, now_ms());
    });
    let what = match outcome {
        Outcome::Ok => return,
        Outcome::Retry => "asked for a retry",
        Outcome::Failed => "failed",
    };
    log(format!(
        "workload {workload} watch '{}': '{}' attempt {} {what}: {}",
        event.watch,
        event.path,
        event.attempt,
        detail.unwrap_or_default()
    ));
}

impl RunGuest for Plugin {
    async fn run() -> Result<(), ()> {
        let Some(mut woken) = WAKE.with(|(_, rx)| rx.borrow_mut().take()) else {
            log("the dispatch loop was started twice");
            return Err(());
        };
        log("dispatch loop started");
        let mut tasks: FuturesUnordered<LocalBoxFuture<'static, ()>> = FuturesUnordered::new();
        loop {
            // Cleared before looking, so a change made from here on queues a
            // wake of its own and cannot be missed.
            WAKE_QUEUED.set(false);
            while let Ok(()) = woken.try_recv() {}
            let now = now_ms();
            let plans = REGISTRY.with_borrow_mut(|r| r.due(now));
            for plan in &plans {
                for (workload, action) in poll(plan, now).await {
                    tasks.push(match action {
                        Action::Hash(req) => hash_and_deliver(workload, req).boxed_local(),
                        Action::Deliver(event) => deliver(workload, event).boxed_local(),
                    });
                }
            }

            let wait = REGISTRY.with_borrow(|r| r.next_wake_ms(now));
            let sleep = async {
                match wait {
                    Some(ms) => {
                        monotonic_clock::wait_for(ms.saturating_mul(1_000_000).max(MIN_SLEEP))
                            .await;
                    }
                    // Nothing is bound, so only a change can be next.
                    None => pending().await,
                }
            }
            .fuse();
            pin_mut!(sleep);

            select! {
                () = sleep => {}
                () = woken.select_next_some() => {}
                () = tasks.select_next_some() => {}
            }
        }
    }
}

#[allow(unsafe_code)]
mod export {
    use super::{Plugin, bindings};
    bindings::export!(Plugin with_types_in bindings);
}
