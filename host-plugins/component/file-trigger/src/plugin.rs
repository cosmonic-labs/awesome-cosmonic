//! WIT bindings around the [`Engine`], and the plugin's filesystem access.
//!
//! The host keeps one plugin store for:
//!
//! - Workload calls to `reader`.
//! - Lifecycle hooks for workload binding and cleanup.
//! - The `wasi:cli/run` dispatch loop.
//!
//! Lifecycle hooks update the engine and wake the loop. The loop runs every
//! folder scan and every handler call as its own task, so a slow workload or a
//! large folder holds up nothing else.

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "plugin", generate_all });
}

use std::cell::{Cell, RefCell};
use std::future::pending;
use std::rc::Rc;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::future::LocalBoxFuture;
use futures::future::{self, Either};
use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _, pin_mut, select};

// `types` is bound twice, because the world both exports it (for `reader`)
// and imports it (for `handler`). What the plugin serves uses the exported
// copy; the events it hands a workload use the imported one.
use bindings::cosmonic::file_trigger::handler::{self, HandlerError};
use bindings::cosmonic::file_trigger::types as event_types;
use bindings::exports::cosmonic::file_trigger::reader::Guest as ReaderGuest;
use bindings::exports::cosmonic::file_trigger::types::{Entry, FileInfo, Listing, ReadError};
use bindings::exports::wasi::cli::run::Guest as RunGuest;
use bindings::exports::wasmcloud::host::workload_lifecycle::{
    Guest as LifecycleGuest, WorkloadInfo,
};
use bindings::wasi::clocks::monotonic_clock;
use bindings::wasi::clocks::system_clock::Instant;
use bindings::wasi::filesystem::preopens;
use bindings::wasi::filesystem::types::{
    Descriptor, DescriptorFlags, DescriptorStat, DescriptorType, ErrorCode, OpenFlags, PathFlags,
};
use bindings::wasi::random::random;
use bindings::wasmcloud::host::identity;
use bindings::wasmcloud::host::workload_call::Target;

use crate::engine::{
    Body, Change, Completion, Dispatch, Engine, Fingerprint, Outcome, ReaderDenied, Reason, Scan,
    ScanJob, Seen, Stamp,
};
use crate::spec::{Binding, MAX_DEPTH, WatchSpec, format_ms, resolve_mount};

/// The handler interface name used by `workload-call`.
const HANDLER: &str = "cosmonic:file-trigger/handler@0.1.0";

/// Minimum loop sleep in nanoseconds, preventing rounding errors from causing a
/// busy loop.
const MIN_SLEEP: u64 = 1_000_000;

/// The most bytes one `reader.read` call returns.
const MAX_READ: u32 = 1024 * 1024;

/// The longest line the plugin writes to its log, in characters.
const MAX_LOG_LINE: usize = 512;

/// The plugin's volume mounts: a descriptor for each, and where it is mounted.
type Mounts = Vec<(Descriptor, String)>;

thread_local! {
    static ENGINE: RefCell<Engine> = RefCell::new(Engine::new(
        (u128::from(random::get_random_u64()) << 64) | u128::from(random::get_random_u64())
    ));
    /// Wake channel for lifecycle hooks, with its receiver owned by the loop.
    static WAKE: (UnboundedSender<()>, RefCell<Option<UnboundedReceiver<()>>>) = {
        let (tx, rx) = unbounded();
        (tx, RefCell::new(Some(rx)))
    };
    /// Whether a wake is pending, coalescing changes until the loop handles them.
    static WAKE_QUEUED: Cell<bool> = const { Cell::new(false) };
    /// The preopened volume mounts, read once.
    static MOUNTS: Rc<Mounts> = Rc::new(preopens::get_directories());
}

fn now_ms() -> u64 {
    monotonic_clock::now() / 1_000_000
}

fn mounts() -> Rc<Mounts> {
    MOUNTS.with(Rc::clone)
}

fn mount_paths() -> Vec<String> {
    mounts().iter().map(|(_, path)| path.clone()).collect()
}

/// Wake the loop to pick up a changed binding.
fn wake() {
    if WAKE_QUEUED.replace(true) {
        return;
    }
    WAKE.with(|(tx, _)| {
        // Fails only if the loop has ended, and then there is nothing to wake.
        let _ = tx.unbounded_send(());
    });
}

/// Write a log line with control characters replaced and length capped, since
/// file names and handler details come from outside the plugin.
fn log(message: impl AsRef<str>) {
    let line: String = message
        .as_ref()
        .chars()
        .take(MAX_LOG_LINE)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    eprintln!("file-trigger: {line}");
}

fn stamp(instant: Option<Instant>) -> Option<Stamp> {
    instant.map(|i| Stamp {
        seconds: i.seconds,
        nanoseconds: i.nanoseconds,
    })
}

fn fingerprint(stat: &DescriptorStat) -> Fingerprint {
    Fingerprint {
        size: stat.size,
        modified: stamp(stat.data_modification_timestamp),
        changed: stamp(stat.status_change_timestamp),
    }
}

fn instant(stamp: Option<Stamp>) -> Option<Instant> {
    stamp.map(|s| Instant {
        seconds: s.seconds,
        nanoseconds: s.nanoseconds,
    })
}

fn describe_error(code: &ErrorCode) -> String {
    match code {
        ErrorCode::Access | ErrorCode::NotPermitted => "permission denied".to_string(),
        ErrorCode::NoEntry => "no such file or folder".to_string(),
        ErrorCode::NotDirectory => "not a folder".to_string(),
        ErrorCode::IsDirectory => "is a folder".to_string(),
        ErrorCode::Loop => "symbolic link".to_string(),
        other => format!("{other:?}").to_lowercase(),
    }
}

/// A folder to read: one of the mounts itself, or a folder opened inside one.
enum Dir {
    Mount(Rc<Mounts>, usize),
    Opened(Descriptor),
}

impl Dir {
    fn get(&self) -> &Descriptor {
        match self {
            Dir::Mount(mounts, index) => &mounts[*index].0,
            Dir::Opened(descriptor) => descriptor,
        }
    }
}

async fn open_dir(parent: &Descriptor, path: &str) -> Result<Descriptor, ErrorCode> {
    parent
        .open_at(
            PathFlags::empty(),
            path.to_string(),
            OpenFlags::DIRECTORY,
            DescriptorFlags::READ,
        )
        .await
}

/// Open a watch's folder.
async fn open_watch(spec: &WatchSpec) -> Result<Dir, ErrorCode> {
    let mounts = mounts();
    let paths: Vec<&str> = mounts.iter().map(|(_, path)| path.as_str()).collect();
    // Checked at bind, but the mounts are only what the host preopened.
    let (index, sub) = resolve_mount(&paths, &spec.folder).ok_or(ErrorCode::NoEntry)?;
    if sub.is_empty() {
        return Ok(Dir::Mount(mounts, index));
    }
    open_dir(&mounts[index].0, &sub).await.map(Dir::Opened)
}

/// Read every entry of a folder.
async fn read_dir(dir: &Descriptor) -> Result<Vec<(DescriptorType, String)>, ErrorCode> {
    let (entries, result) = dir.read_directory();
    let entries = entries.collect().await;
    result.await?;
    Ok(entries
        .into_iter()
        .filter(|entry| entry.name != "." && entry.name != "..")
        .map(|entry| (entry.type_, entry.name))
        .collect())
}

/// Find the regular files a watch covers. Files and folders beyond
/// `max_entries` are left out and the listing marked incomplete. A subfolder
/// or file that cannot be read is named in `unreadable` and the scan goes on,
/// so one entry with the wrong permissions does not stop the whole watch.
async fn scan(spec: &WatchSpec, max_entries: usize) -> Scan {
    let root = match open_watch(spec).await {
        Ok(root) => root,
        Err(ErrorCode::NoEntry) => return Scan::Missing,
        Err(code) => return Scan::Failed(describe_error(&code)),
    };
    let mut files = Vec::new();
    let mut unreadable = Vec::new();
    let mut tracked = 0usize;
    let mut pending = vec![(root, String::new(), 1usize)];
    while let Some((dir, prefix, depth)) = pending.pop() {
        let entries = match read_dir(dir.get()).await {
            Ok(entries) => entries,
            // The watch's own folder: nothing can be concluded.
            Err(code) if prefix.is_empty() => return Scan::Failed(describe_error(&code)),
            // A subfolder removed since it was listed holds nothing now.
            Err(ErrorCode::NoEntry) => continue,
            Err(_) => {
                unreadable.push(prefix.trim_end_matches('/').to_string());
                continue;
            }
        };
        for (kind, name) in entries {
            let path = format!("{prefix}{name}");
            match kind {
                DescriptorType::Directory if depth < MAX_DEPTH && spec.enters_folder(&name) => {
                    tracked += 1;
                    if tracked > max_entries {
                        return Scan::Listed {
                            files,
                            complete: false,
                            unreadable,
                        };
                    }
                    match open_dir(dir.get(), &name).await {
                        Ok(sub) => pending.push((Dir::Opened(sub), format!("{path}/"), depth + 1)),
                        Err(ErrorCode::NoEntry) => {}
                        Err(_) => unreadable.push(path),
                    }
                }
                DescriptorType::RegularFile if spec.covers_file(&name) => {
                    tracked += 1;
                    if tracked > max_entries {
                        return Scan::Listed {
                            files,
                            complete: false,
                            unreadable,
                        };
                    }
                    match dir.get().stat_at(PathFlags::empty(), name).await {
                        Ok(stat) if matches!(stat.type_, DescriptorType::RegularFile) => {
                            files.push(Seen {
                                path,
                                fingerprint: fingerprint(&stat),
                            });
                        }
                        // Replaced by something else, or removed, since listed.
                        Ok(_) | Err(ErrorCode::NoEntry) => {}
                        Err(_) => unreadable.push(path),
                    }
                }
                // Symbolic links are never followed, and nothing else is a file.
                _ => {}
            }
        }
    }
    Scan::Listed {
        files,
        complete: true,
        unreadable,
    }
}

struct Plugin;

impl LifecycleGuest for Plugin {
    /// Parse declared watches from the binding, failing deployment on invalid
    /// configuration or folders outside the plugin's mounts.
    async fn on_workload_bind(workload: WorkloadInfo) -> Result<(), String> {
        let ours = || {
            workload.interfaces.iter().filter(|binding| {
                binding.namespace == "cosmonic" && binding.package == "file-trigger"
            })
        };
        let refuse = |err: String| {
            format!(
                "cosmonic:file-trigger binding of workload '{}': {err}",
                workload.name
            )
        };
        let entries = ours().map(|binding| {
            binding
                .config
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
        });
        let binding = Binding::parse_entries(entries).map_err(refuse)?;
        let grants = |interface: &str| {
            ours().any(|binding| binding.interfaces.iter().any(|name| name == interface))
        };
        if !grants("handler") && !binding.watches.is_empty() {
            // Without `handler` the host routes no call from this plugin to
            // the workload, so every event would be held forever and quietly.
            // Refusing the bind is how the mistake gets seen.
            return Err(refuse(
                "no entry lists the `handler` interface, so its watches could never be \
                 delivered"
                    .to_string(),
            ));
        }
        let mounts = mount_paths();
        for (name, spec) in &binding.watches {
            if resolve_mount(&mounts, &spec.folder).is_none() {
                let available = if mounts.is_empty() {
                    "the plugin has no volume mounts".to_string()
                } else {
                    format!("the plugin's volume mounts are {}", mounts.join(", "))
                };
                return Err(refuse(format!(
                    "watch '{name}': '{}' is not inside a volume mount; {available}",
                    spec.folder
                )));
            }
        }
        let can_read = grants("reader");

        let declared: Vec<String> = binding
            .watches
            .iter()
            .map(|(name, spec)| {
                format!(
                    "'{name}' on {}{}",
                    spec.folder,
                    if spec.recursive { " (recursive)" } else { "" }
                )
            })
            .collect();
        let limits = &binding.limits;
        log(format!(
            "bound workload {} ({}): {}; polling every {}, settling for {}{}",
            workload.id,
            workload.name,
            if declared.is_empty() {
                "no watches".to_string()
            } else {
                declared.join(", ")
            },
            format_ms(limits.poll_interval_ms),
            format_ms(limits.settle_ms),
            if can_read { "; may read" } else { "" },
        ));
        let report =
            ENGINE.with_borrow_mut(|engine| engine.bind(&workload.id, binding, can_read, now_ms()));
        for name in report.dropped {
            log(format!(
                "workload {} no longer watches '{name}'",
                workload.id
            ));
        }
        wake();
        Ok(())
    }

    async fn on_workload_unbind(id: String) {
        if ENGINE.with_borrow_mut(|engine| engine.unbind(&id)) {
            log(format!("unbound workload {id}"));
        }
        wake();
    }
}

fn read_error(denied: ReaderDenied) -> ReadError {
    match denied {
        ReaderDenied::AccessDenied => ReadError::AccessDenied,
        ReaderDenied::UnknownWatch => ReadError::UnknownWatch,
    }
}

fn file_read_error(code: ErrorCode) -> ReadError {
    match code {
        ErrorCode::NoEntry | ErrorCode::NotDirectory => ReadError::NotFound,
        ErrorCode::IsDirectory => ReadError::InvalidPath("the path names a folder".to_string()),
        ErrorCode::Loop => ReadError::InvalidPath("the path names a symbolic link".to_string()),
        other => ReadError::Other(Some(describe_error(&other))),
    }
}

/// The caller's watch and its checked path.
fn reader_scope(watch: &str, path: Option<&str>) -> Result<(WatchSpec, usize), ReadError> {
    let workload = identity::get_workload_id();
    let (spec, max_entries) = ENGINE
        .with_borrow(|engine| engine.reader_watch(&workload, watch))
        .map_err(read_error)?;
    if let Some(path) = path {
        spec.check_path(path).map_err(ReadError::InvalidPath)?;
    }
    Ok((spec, max_entries))
}

/// Open the regular file at `path` in a watch's folder, one component at a
/// time and without following symbolic links, so a link to a folder cannot
/// lead a read anywhere a scan would not go.
async fn open_file(
    spec: &WatchSpec,
    path: &str,
) -> Result<(Descriptor, DescriptorStat), ReadError> {
    let mut dir = open_watch(spec).await.map_err(file_read_error)?;
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
    for folder in folders.split('/').filter(|folder| !folder.is_empty()) {
        let next = dir
            .get()
            .open_at(
                PathFlags::empty(),
                folder.to_string(),
                OpenFlags::DIRECTORY,
                DescriptorFlags::READ,
            )
            .await
            .map_err(file_read_error)?;
        dir = Dir::Opened(next);
    }
    let file = dir
        .get()
        .open_at(
            PathFlags::empty(),
            name.to_string(),
            OpenFlags::empty(),
            DescriptorFlags::READ,
        )
        .await
        .map_err(file_read_error)?;
    let stat = file.stat().await.map_err(file_read_error)?;
    if !matches!(stat.type_, DescriptorType::RegularFile) {
        return Err(ReadError::InvalidPath(
            "the path does not name a regular file".to_string(),
        ));
    }
    Ok((file, stat))
}

fn file_info(stat: &DescriptorStat) -> FileInfo {
    FileInfo {
        size: stat.size,
        modified_at: stat.data_modification_timestamp,
    }
}

impl ReaderGuest for Plugin {
    async fn list(watch: String) -> Result<Listing, ReadError> {
        let (spec, max_entries) = reader_scope(&watch, None)?;
        match scan(&spec, max_entries).await {
            Scan::Listed {
                files,
                complete,
                unreadable,
            } => Ok(Listing {
                entries: files
                    .into_iter()
                    .map(|seen| Entry {
                        path: seen.path,
                        info: FileInfo {
                            size: seen.fingerprint.size,
                            modified_at: instant(seen.fingerprint.modified),
                        },
                    })
                    .collect(),
                complete: complete && unreadable.is_empty(),
            }),
            Scan::Missing => Ok(Listing {
                entries: Vec::new(),
                complete: true,
            }),
            Scan::Failed(reason) => Err(ReadError::Other(Some(reason))),
        }
    }

    async fn stat(watch: String, path: String) -> Result<FileInfo, ReadError> {
        let (spec, _) = reader_scope(&watch, Some(&path))?;
        let (_, stat) = open_file(&spec, &path).await?;
        Ok(file_info(&stat))
    }

    async fn read(
        watch: String,
        path: String,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>, ReadError> {
        let (spec, _) = reader_scope(&watch, Some(&path))?;
        let (file, stat) = open_file(&spec, &path).await?;
        let want = len.min(MAX_READ) as usize;
        if want == 0 || offset >= stat.size {
            return Ok(Vec::new());
        }
        let (mut bytes, result) = file.read_via_stream(offset);
        let mut buf: Vec<u8> = Vec::with_capacity(want);
        loop {
            let (status, filled) = bytes.read(buf).await;
            buf = filled;
            match status {
                wit_bindgen::StreamResult::Complete(_) if buf.len() < want => {
                    buf.reserve_exact(want - buf.len());
                }
                wit_bindgen::StreamResult::Complete(_) => break,
                wit_bindgen::StreamResult::Dropped | wit_bindgen::StreamResult::Cancelled => {
                    // The stream ended: at end of file, or on an error the
                    // future reports.
                    drop(bytes);
                    result.await.map_err(file_read_error)?;
                    buf.truncate(want);
                    return Ok(buf);
                }
            }
        }
        buf.truncate(want);
        Ok(buf)
    }
}

fn event_info(fingerprint: &Fingerprint) -> event_types::FileInfo {
    event_types::FileInfo {
        size: fingerprint.size,
        modified_at: instant(fingerprint.modified),
    }
}

/// Deliver one event and report how it ended.
///
/// Opening the target and starting its call without an intervening `await`
/// keeps another delivery's task-scoped handle from changing the route.
///
/// A call still running after `timeout_ms` is dropped, which cancels it, and
/// ends as [`Outcome::TimedOut`].
async fn deliver(dispatch: Dispatch, timeout_ms: u64) -> (Dispatch, Outcome, Option<String>) {
    let timeout = monotonic_clock::wait_for(timeout_ms.saturating_mul(1_000_000));
    let call = match &dispatch.body {
        Body::Change { path, change } => {
            let event = event_types::FileEvent {
                id: dispatch.id.clone(),
                watch: dispatch.watch.clone(),
                path: path.clone(),
                change: match change {
                    Change::Created(fp) => event_types::Change::Created(event_info(fp)),
                    Change::Modified(fp) => event_types::Change::Modified(event_info(fp)),
                    Change::Deleted => event_types::Change::Deleted,
                },
                attempt: dispatch.attempt,
            };
            let Some(target) = Target::open(&dispatch.workload, HANDLER) else {
                return (dispatch, Outcome::Undeliverable, None);
            };
            let result = within(handler::on_change(event), timeout).await;
            drop(target);
            result
        }
        Body::Resync(reason) => {
            let event = event_types::ResyncEvent {
                id: dispatch.id.clone(),
                watch: dispatch.watch.clone(),
                reason: match reason {
                    Reason::Started => event_types::ResyncReason::Started,
                    Reason::Overflow => event_types::ResyncReason::Overflow,
                },
                attempt: dispatch.attempt,
            };
            let Some(target) = Target::open(&dispatch.workload, HANDLER) else {
                return (dispatch, Outcome::Undeliverable, None);
            };
            let result = within(handler::on_resync(event), timeout).await;
            drop(target);
            result
        }
    };
    let Some(call) = call else {
        return (dispatch, Outcome::TimedOut, None);
    };
    match call {
        Ok(()) => (dispatch, Outcome::Handled, None),
        Err(HandlerError::Retry(detail)) => (dispatch, Outcome::Retry, detail),
        Err(HandlerError::Failed(detail) | HandlerError::Other(detail)) => {
            (dispatch, Outcome::Failed, detail)
        }
    }
}

/// Run `call` until it finishes or `timeout` fires, whichever is first.
/// `call` is polled first, so a call started right after `Target::open` is
/// made before anything else can run.
async fn within<T>(call: impl Future<Output = T>, timeout: impl Future<Output = ()>) -> Option<T> {
    pin_mut!(call);
    pin_mut!(timeout);
    match future::select(call, timeout).await {
        Either::Left((result, _)) => Some(result),
        Either::Right(((), _)) => None,
    }
}

/// Tell the engine a delivery ended, and log anything but plain success.
fn settle(dispatch: &Dispatch, outcome: Outcome, detail: Option<String>) {
    let completion = ENGINE.with_borrow_mut(|engine| engine.complete(dispatch, outcome, now_ms()));
    let what = match &dispatch.body {
        Body::Change { path, .. } => format!("event for '{path}'"),
        Body::Resync(Reason::Started) => "started resync".to_string(),
        Body::Resync(Reason::Overflow) => "overflow resync".to_string(),
    };
    let detail = detail.map(|d| format!(": {d}")).unwrap_or_default();
    let line = match (outcome, completion) {
        (Outcome::Handled, _) | (_, Completion::Stale) => return,
        (Outcome::Undeliverable, Completion::Blocked { first: true }) => format!(
            "workload {} cannot be called; its events wait until it can",
            dispatch.workload
        ),
        (Outcome::Undeliverable, _) => return,
        (Outcome::Failed, _) => format!("{what} failed{detail}"),
        (Outcome::TimedOut, Completion::RetryIn(wait)) => format!(
            "{what} did not finish in time and was cancelled; retrying in {}",
            format_ms(wait)
        ),
        (Outcome::TimedOut, _) => format!(
            "{what} did not finish in time and was cancelled; gave up after {} attempts",
            dispatch.attempt
        ),
        (Outcome::Retry, Completion::RetryIn(wait)) => {
            format!("{what} will be retried in {}{detail}", format_ms(wait))
        }
        (Outcome::Retry, _) => {
            format!("{what} gave up after {} attempts{detail}", dispatch.attempt)
        }
    };
    log(format!(
        "workload {} watch '{}': {line}",
        dispatch.workload, dispatch.watch
    ));
}

/// Record a scan, and log a folder that stops or starts being readable.
fn observed(job: &ScanJob, scan: Scan) {
    let report = ENGINE.with_borrow_mut(|engine| engine.observe(job, now_ms(), scan));
    let at = format!(
        "workload {} watch '{}' on {}",
        job.workload, job.watch, job.spec.folder
    );
    if let Some(reason) = report.failed {
        log(format!(
            "{at}: cannot read the folder ({reason}); its files are left as they were until \
             it can be read"
        ));
    }
    if report.recovered {
        log(format!("{at}: the folder can be read again"));
    }
    if !report.unreadable.is_empty() {
        log(format!(
            "{at}: cannot read {}; what is there is left as it was until it can be read",
            listed(&report.unreadable)
        ));
    }
    if !report.readable_again.is_empty() {
        log(format!(
            "{at}: can read {} again",
            listed(&report.readable_again)
        ));
    }
    if report.overflowed {
        log(format!(
            "{at}: more than {} files and folders; those beyond the limit get no events",
            job.max_entries
        ));
    }
}

/// Paths for a log line: the first few, quoted, and how many more.
fn listed(paths: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut text = paths
        .iter()
        .take(SHOWN)
        .map(|path| format!("'{path}'"))
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SHOWN {
        text.push_str(&format!(" and {} more", paths.len() - SHOWN));
    }
    text
}

enum Done {
    Scanned(ScanJob, Scan),
    Delivered(Dispatch, Outcome, Option<String>),
}

impl RunGuest for Plugin {
    async fn run() -> Result<(), ()> {
        let Some(mut woken) = WAKE.with(|(_, rx)| rx.borrow_mut().take()) else {
            log("the dispatch loop was started twice");
            return Err(());
        };
        let mounts = mount_paths();
        log(format!(
            "dispatch loop started; volume mounts: {}",
            if mounts.is_empty() {
                "none".to_string()
            } else {
                mounts.join(", ")
            }
        ));
        let mut work: FuturesUnordered<LocalBoxFuture<'static, Done>> = FuturesUnordered::new();
        loop {
            // Cleared before looking, so a change made from here on queues a
            // wake of its own and cannot be missed.
            WAKE_QUEUED.set(false);
            while let Ok(()) = woken.try_recv() {}
            let now = now_ms();
            for job in ENGINE.with_borrow_mut(|engine| engine.due_scans(now)) {
                work.push(
                    async move {
                        let found = scan(&job.spec, job.max_entries).await;
                        Done::Scanned(job, found)
                    }
                    .boxed_local(),
                );
            }
            for dispatch in ENGINE.with_borrow_mut(|engine| engine.poll(now)) {
                let timeout_ms = ENGINE
                    .with_borrow(|engine| engine.handler_timeout_ms(&dispatch.workload))
                    .unwrap_or(u64::MAX / 1_000_000);
                work.push(
                    deliver(dispatch, timeout_ms)
                        .map(|(dispatch, outcome, detail)| {
                            Done::Delivered(dispatch, outcome, detail)
                        })
                        .boxed_local(),
                );
            }

            let wait = ENGINE.with_borrow(|engine| engine.next_wake(now));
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
                done = work.select_next_some() => match done {
                    Done::Scanned(job, found) => observed(&job, found),
                    Done::Delivered(dispatch, outcome, detail) => {
                        settle(&dispatch, outcome, detail);
                    }
                },
            }
        }
    }
}

bindings::export!(Plugin with_types_in bindings);
