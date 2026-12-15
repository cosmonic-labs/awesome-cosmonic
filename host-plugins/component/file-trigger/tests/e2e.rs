//! End-to-end test: load the plugin into a real host with a folder mounted
//! into it, deploy the observer workload beside it, change files in that
//! folder, and check that events arrive the way `cosmonic:file-trigger` says
//! they do.
//!
//! ```sh
//! WASH=/path/to/wash cargo e2e
//! ```
//!
//! `cargo e2e` is an alias for `cargo test --test e2e -- --ignored --nocapture`.
//! The test is ignored by default because it needs a `wash` built with the
//! `host-component-plugins` feature, v2.12.2 or later for plugin volumes,
//! which the released binaries are not.
//!
//! It is one test and not one per rule. Starting a host is the slow part, so
//! the rules are checked in order against a single run of it. Every check is
//! reported, and the test fails at the end if any of them did.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

/// Where the observer's `.wash/config.yaml` has `wash dev` listen.
const BASE: &str = "http://127.0.0.1:8788";

/// One `observer: change ...` line: an event as the workload's handler saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Event {
    watch: String,
    path: String,
    kind: String,
    size: Option<u64>,
    id: String,
    attempt: u32,
}

/// A `key=value` field of an observer log line.
fn field<'a>(fields: &'a str, key: &str) -> Option<&'a str> {
    fields
        .split_whitespace()
        .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
}

impl Event {
    fn parse(line: &str) -> Option<Self> {
        let (_, fields) = line.split_once("observer: change ")?;
        Some(Self {
            watch: field(fields, "watch")?.to_string(),
            path: field(fields, "path")?.to_string(),
            kind: field(fields, "kind")?.to_string(),
            size: field(fields, "size")?.parse().ok(),
            id: field(fields, "id")?.to_string(),
            attempt: field(fields, "attempt")?.parse().ok()?,
        })
    }

    fn is(&self, watch: &str, path: &str, kind: &str) -> bool {
        self.watch == watch && self.path == path && self.kind == kind
    }
}

/// The host: `wash dev` run in the observer's directory, logging to a file.
struct Host {
    child: Option<Child>,
    log: PathBuf,
}

impl Host {
    fn start(wash: &str, workload: &Path, prebuilt: bool, log: PathBuf) -> Self {
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .expect("open the host log");
        let stderr = stdout
            .try_clone()
            .expect("share the host log between stdout and stderr");
        let mut command = Command::new(wash);
        if prebuilt {
            // Keep the validated components unchanged.
            command.env("WASH_DEV", "{ command = \"true\" }");
        }
        let child = command
            .arg("dev")
            .current_dir(workload)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap_or_else(|err| panic!("could not run `{wash} dev`: {err}"));
        Self {
            child: Some(child),
            log,
        }
    }

    /// Whether the host process has ended.
    fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
    }

    /// Everything the host, the plugin and the workload have logged so far.
    fn log(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.log).unwrap_or_default()).into_owned()
    }

    fn logged(&self, text: &str) -> bool {
        self.log().contains(text)
    }

    fn count(&self, text: &str) -> usize {
        self.log().matches(text).count()
    }

    /// Every event the workload has handled, oldest first.
    fn events(&self) -> Vec<Event> {
        self.log().lines().filter_map(Event::parse).collect()
    }

    /// The events for one path, oldest first.
    fn events_for(&self, watch: &str, path: &str) -> Vec<Event> {
        self.events()
            .into_iter()
            .filter(|event| event.watch == watch && event.path == path)
            .collect()
    }

    /// Wait up to `seconds` for an event that satisfies `wanted`.
    fn wait_for_event(&self, seconds: u64, wanted: impl Fn(&Event) -> bool) -> bool {
        wait_until(seconds, || self.events().iter().any(&wanted))
    }

    /// Interrupt the host and wait for it to go, so it unbinds its workloads
    /// on the way down.
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = kill_process(Pid::from_child(&child), Signal::INT);
        if !wait_until(15, || !matches!(child.try_wait(), Ok(None))) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Host {
    /// So a check that panics does not leave a host holding the port.
    fn drop(&mut self) {
        self.stop();
    }
}

/// The observer's HTTP routes, which call `reader` on its behalf.
struct Observer(ureq::Agent);

impl Observer {
    fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            // A refusal is an answer to check, not a failed request.
            .http_status_as_error(false)
            // The host is on loopback whatever the environment says.
            .proxy(None)
            .build();
        Self(config.into())
    }

    /// The status and body of a `GET`, or `None` if the host did not answer.
    fn get(&self, path: &str) -> Option<(u16, String)> {
        let mut response = self.0.get(format!("{BASE}{path}")).call().ok()?;
        let body = response.body_mut().read_to_string().ok()?;
        Some((response.status().as_u16(), body))
    }
}

/// One run of the host, and what has been checked against it so far.
struct Run {
    host: Host,
    observer: Observer,
    passed: usize,
    failed: Vec<String>,
}

impl Run {
    fn section(&self, title: &str) {
        println!("{title}");
    }

    fn check(&mut self, what: impl AsRef<str>, ok: bool) {
        self.check_or(what, ok, String::new);
    }

    /// A check that has something to say about why it failed.
    fn check_or(&mut self, what: impl AsRef<str>, ok: bool, detail: impl FnOnce() -> String) {
        let what = what.as_ref();
        if ok {
            self.passed += 1;
            println!("  ok    {what}");
            return;
        }
        println!("  FAIL  {what}");
        let detail = detail();
        if !detail.is_empty() {
            println!("        {detail}");
        }
        self.failed.push(what.to_string());
    }

    /// Expect a `GET` to answer with a status and a body containing `text`.
    fn expect(&mut self, what: &str, path: &str, status: u16, text: &str) {
        let got = self.observer.get(path);
        let ok = matches!(&got, Some((code, body)) if *code == status && body.contains(text));
        self.check_or(what, ok, || {
            format!("expected {status} containing '{text}', got {got:?}")
        });
    }
}

/// Poll `done` until it holds or `seconds` have passed, and say which.
fn wait_until(seconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
}

fn pause(millis: u64) {
    sleep(Duration::from_millis(millis));
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
}

fn append(path: &Path, text: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap_or_else(|err| panic!("open {}: {err}", path.display()));
    file.write_all(text.as_bytes()).expect("append");
}

/// Take away every permission on a folder, so the plugin cannot read it.
fn lock(folder: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(folder, fs::Permissions::from_mode(0o000)).expect("lock a folder");
}

/// Give a locked folder its permissions back, if it is there.
fn unlock(folder: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o755));
}

/// `wash build` in a project directory.
fn build(wash: &str, project: &Path) {
    let output = Command::new(wash).arg("build").current_dir(project).output().unwrap_or_else(|err| {
        panic!("could not run `{wash} build`: {err}. Set WASH to a wash built with host-component-plugins.")
    });
    assert!(
        output.status.success(),
        "`{wash} build` failed in {}:\n{}",
        project.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Start a host and wait until the workload serves HTTP.
fn start(wash: &str, workload: &Path, prebuilt: bool, log: PathBuf) -> (Host, Observer) {
    let mut host = Host::start(wash, workload, prebuilt, log);
    let observer = Observer::new();
    let serving = |observer: &Observer| matches!(observer.get("/list?watch=drop"), Some((200, _)));
    wait_until(90, || host.exited() || serving(&observer));
    assert!(
        serving(&observer),
        "the host never served the workload:\n{}",
        host.log()
    );
    (host, observer)
}

#[test]
#[ignore = "needs a wash built with host-component-plugins: WASH=/path/to/wash cargo e2e"]
#[allow(clippy::too_many_lines)]
fn files_trigger_the_way_the_contract_says() {
    let wash = std::env::var("WASH").unwrap_or_else(|_| "wash".to_string());
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workload = plugin.join("tests/fixtures/observer");

    let prebuilt = std::env::var("FILE_TRIGGER_E2E_PREBUILT").as_deref() == Ok("1");
    if prebuilt {
        for component in [
            plugin.join("target/wasm32-wasip2/release/file_trigger.wasm"),
            workload.join("target/wasm32-wasip2/release/observer.wasm"),
        ] {
            assert!(
                component.is_file(),
                "missing prebuilt component: {}",
                component.display()
            );
        }
        println!("using the validated plugin and observer components");
    } else {
        println!("building the plugin and the observer workload");
        build(&wash, plugin);
        build(&wash, &workload);
    }

    // The folder the fixture mounts into the plugin, fresh for every run.
    let inbox = workload.join("inbox");
    let locked = inbox.join("tree/locked");
    unlock(&locked);
    let _ = fs::remove_dir_all(&inbox);
    let drop_dir = inbox.join("drop");
    let tree = inbox.join("tree");
    fs::create_dir_all(&drop_dir).expect("create inbox/drop");
    fs::create_dir_all(&tree).expect("create inbox/tree");
    write(&drop_dir.join("existing.txt"), "here before the start\n");

    let log = std::env::temp_dir().join(format!("file-trigger-e2e-{}.log", std::process::id()));
    File::create(&log).expect("create the host log");
    let (host, observer) = start(&wash, &workload, prebuilt, log);
    println!("started the host (log: {})", host.log.display());
    let mut run = Run {
        host,
        observer,
        passed: 0,
        failed: Vec::new(),
    };

    run.section("starting");
    run.check(
        "the plugin found its volume mount",
        run.host
            .logged("file-trigger: dispatch loop started; volume mounts: /inbox"),
    );
    let started = wait_until(10, || {
        run.host.logged("resync watch=drop reason=started")
            && run.host.logged("resync watch=tree reason=started")
    });
    run.check("each watch begins with a started resync", started);
    pause(1_500);
    run.check(
        "a file present at the start is recorded, not delivered",
        run.host.events_for("drop", "existing.txt").is_empty(),
    );

    run.section("created, modified, deleted");
    let csv = drop_dir.join("a.csv");
    write(&csv, "hello orders\n");
    run.check(
        "a new file is delivered as created",
        run.host.wait_for_event(10, |e| {
            e.is("drop", "a.csv", "created") && e.size == Some(13)
        }),
    );
    run.check(
        "the handler reads it back through reader",
        run.host
            .logged("observer: read watch=drop path=a.csv bytes=13 text=hello_orders_"),
    );
    append(&csv, "more\n");
    run.check(
        "a change to it is delivered as modified",
        run.host.wait_for_event(10, |e| {
            e.is("drop", "a.csv", "modified") && e.size == Some(18)
        }),
    );
    fs::rename(&csv, drop_dir.join("renamed.csv")).expect("rename");
    run.check(
        "a rename is a deletion at the old path",
        run.host
            .wait_for_event(10, |e| e.is("drop", "a.csv", "deleted")),
    );
    run.check(
        "and a creation at the new one",
        run.host
            .wait_for_event(10, |e| e.is("drop", "renamed.csv", "created")),
    );
    fs::remove_file(drop_dir.join("renamed.csv")).expect("remove");
    run.check(
        "a removed file is delivered as deleted",
        run.host
            .wait_for_event(10, |e| e.is("drop", "renamed.csv", "deleted")),
    );
    let ids: BTreeSet<String> = run.host.events().into_iter().map(|e| e.id).collect();
    run.check(
        "every event has its own id",
        ids.len() == run.host.events().len(),
    );

    // A handler that never returns. It runs out its time limit in the
    // background while the sections below go on.
    write(&drop_dir.join("hang-1.txt"), "never finishes\n");
    let hung = run
        .host
        .wait_for_event(10, |e| e.is("drop", "hang-1.txt", "created"));

    run.section("settling");
    let growing = drop_dir.join("growing.log");
    write(&growing, "chunk 0\n");
    for i in 1..6 {
        pause(250);
        append(&growing, &format!("chunk {i}\n"));
    }
    run.host
        .wait_for_event(10, |e| e.is("drop", "growing.log", "created"));
    pause(1_500);
    let seen = run.host.events_for("drop", "growing.log");
    run.check_or(
        "a file still being written is delivered once, at its final size",
        seen.len() == 1 && seen[0].size == Some(48),
        || format!("{seen:?}"),
    );

    run.section("patterns and subfolders");
    fs::create_dir_all(tree.join("sub/.git")).expect("create subfolders");
    write(&tree.join("sub/n.txt"), "nested\n");
    write(&tree.join("sub/n.bin"), "not a text file\n");
    write(&tree.join("sub/.git/x.txt"), "in an excluded folder\n");
    write(&drop_dir.join("draft.tmp"), "a temporary name\n");
    run.check(
        "a recursive watch delivers files in subfolders by relative path",
        run.host
            .wait_for_event(10, |e| e.is("tree", "sub/n.txt", "created")),
    );
    pause(1_500);
    let stray: Vec<Event> = run
        .host
        .events()
        .into_iter()
        .filter(|e| ["sub/n.bin", "sub/.git/x.txt", "draft.tmp"].contains(&e.path.as_str()))
        .collect();
    run.check_or(
        "files outside the patterns, in excluded folders, or with temporary names get no events",
        stray.is_empty(),
        || format!("{stray:?}"),
    );

    run.section("unreadable subfolders");
    fs::create_dir_all(&locked).expect("create tree/locked");
    write(&locked.join("inside.txt"), "behind a lock\n");
    run.host
        .wait_for_event(10, |e| e.is("tree", "locked/inside.txt", "created"));
    lock(&locked);
    run.check(
        "a subfolder that cannot be read is reported once",
        wait_until(5, || {
            run.host
                .logged("watch 'tree' on /inbox/tree: cannot read 'locked'")
        }),
    );
    write(&tree.join("free.txt"), "next to the lock\n");
    run.check(
        "the rest of the watch is still delivered",
        run.host
            .wait_for_event(10, |e| e.is("tree", "free.txt", "created")),
    );
    run.expect(
        "list says the listing is incomplete",
        "/list?watch=tree",
        200,
        "complete=false",
    );
    unlock(&locked);
    run.check(
        "the subfolder is reported readable again",
        wait_until(5, || run.host.logged("can read 'locked' again")),
    );
    pause(1_000);
    run.check(
        "files in the subfolder were never taken for deleted",
        run.host
            .events_for("tree", "locked/inside.txt")
            .iter()
            .all(|e| e.kind != "deleted"),
    );
    run.check(
        "a scan error is not a folder failure",
        !run.host
            .logged("watch 'tree' on /inbox/tree: cannot read the folder"),
    );

    run.section("one event per path at a time");
    let slow = drop_dir.join("slow-1.txt");
    write(&slow, "v1\n");
    run.host
        .wait_for_event(10, |e| e.is("drop", "slow-1.txt", "created"));
    // The handler takes two seconds; change the file twice meanwhile.
    pause(300);
    write(&slow, "v2!\n");
    pause(800);
    write(&slow, "v3!!\n");
    let finished = wait_until(10, || run.host.logged("observer: finished path=slow-1.txt"));
    run.check("the slow handler finishes", finished);
    run.host
        .wait_for_event(10, |e| e.is("drop", "slow-1.txt", "modified"));
    pause(3_000);
    let seen = run.host.events_for("drop", "slow-1.txt");
    run.check_or(
        "changes during a handler are delivered afterwards as one event, at the newest state",
        seen.len() == 2 && seen[1].kind == "modified" && seen[1].size == Some(5),
        || format!("{seen:?}"),
    );

    run.section("retries and failures");
    write(&drop_dir.join("retry-1.txt"), "r\n");
    write(&drop_dir.join("fail-1.txt"), "f\n");
    run.host
        .wait_for_event(10, |e| e.path == "retry-1.txt" && e.attempt == 3);
    pause(1_500);
    let retried = run.host.events_for("drop", "retry-1.txt");
    run.check_or(
        "retry redelivers the same event with a rising attempt",
        retried.len() == 3
            && retried.iter().all(|e| e.id == retried[0].id)
            && retried.iter().map(|e| e.attempt).collect::<Vec<_>>() == [1, 2, 3],
        || format!("{retried:?}"),
    );
    let failed = run.host.events_for("drop", "fail-1.txt");
    run.check_or("failed is not redelivered", failed.len() == 1, || {
        format!("{failed:?}")
    });
    run.check(
        "the failure is logged with its detail",
        run.host
            .logged("event for 'fail-1.txt' failed: this file always fails"),
    );

    run.section("time limits");
    run.check("the hanging handler was called", hung);
    let gave_up = wait_until(20, || {
        run.host
            .logged("event for 'hang-1.txt' did not finish in time and was cancelled; gave up after 3 attempts")
    });
    let hangs = run.host.events_for("drop", "hang-1.txt");
    run.check_or(
        "a call past handler-timeout is cancelled and retried, then given up",
        gave_up
            && hangs.iter().map(|e| e.attempt).collect::<Vec<_>>() == [1, 2, 3]
            && hangs.iter().all(|e| e.id == hangs[0].id),
        || format!("{hangs:?}"),
    );
    // Each attempt would have finished 8 seconds after it began.
    let hang_over = Instant::now() + Duration::from_secs(9);

    run.section("reader");
    let listed = run.observer.get("/list?watch=drop");
    run.check_or(
        "list shows the files the watch covers",
        listed.as_ref().is_some_and(|(status, body)| {
            *status == 200
                && body.contains("existing.txt\t22\n")
                && body.contains("growing.log\t48\n")
                && !body.contains("draft.tmp")
                && body.ends_with("complete=true\n")
        }),
        || format!("{listed:?}"),
    );
    run.expect(
        "read returns a file's bytes",
        "/read?watch=tree&path=sub/n.txt",
        200,
        "nested",
    );
    run.expect(
        "read starts at an offset",
        "/read?watch=tree&path=sub/n.txt&offset=2",
        200,
        "sted",
    );
    let past_end = run
        .observer
        .get("/read?watch=tree&path=sub/n.txt&offset=99");
    run.check_or(
        "an offset past the end reads nothing",
        past_end == Some((200, String::new())),
        || format!("{past_end:?}"),
    );
    // Several megabytes take many stream writes to cross from the plugin to
    // the workload, so a read that only worked in one piece would show here.
    let big: String = (0..300_000).map(|n| format!("line {n:06}\n")).collect();
    write(&tree.join("sub/big.txt"), &big);
    let read_big = run.observer.get("/read?watch=tree&path=sub/big.txt");
    run.check_or(
        "read streams a large file whole",
        read_big
            .as_ref()
            .is_some_and(|(status, body)| *status == 200 && *body == big),
        || {
            format!(
                "{:?}",
                read_big
                    .as_ref()
                    .map(|(status, body)| (status, body.len(), big.len()))
            )
        },
    );
    run.expect(
        "stat describes a file",
        "/stat?watch=drop&path=existing.txt",
        200,
        "size=22",
    );
    run.expect(
        "a path that climbs out of the watch is refused",
        "/read?watch=drop&path=../tree/sub/n.txt",
        400,
        "invalid-path",
    );
    run.expect(
        "an absolute path is refused",
        "/read?watch=drop&path=/etc/passwd",
        400,
        "invalid-path",
    );
    run.expect(
        "a file the patterns exclude cannot be read",
        "/read?watch=tree&path=sub/n.bin",
        400,
        "invalid-path",
    );
    run.expect(
        "a file in an excluded folder cannot be read",
        "/read?watch=tree&path=sub/.git/x.txt",
        400,
        "invalid-path",
    );
    run.expect(
        "a subfolder of a watch that is not recursive cannot be read",
        "/read?watch=drop&path=sub/x.txt",
        400,
        "not recursive",
    );
    run.expect(
        "a watch the binding does not declare is unknown",
        "/list?watch=elsewhere",
        404,
        "unknown-watch",
    );
    run.expect(
        "a missing file is not-found",
        "/stat?watch=drop&path=gone.txt",
        404,
        "not-found",
    );

    run.section("symbolic links");
    std::os::unix::fs::symlink("n.txt", tree.join("sub/link.txt")).expect("link a file");
    std::os::unix::fs::symlink("sub", tree.join("hop")).expect("link a folder");
    pause(1_500);
    let linked: Vec<Event> = run
        .host
        .events()
        .into_iter()
        .filter(|e| e.path == "sub/link.txt" || e.path.starts_with("hop/"))
        .collect();
    run.check_or(
        "a symbolic link, to a file or a folder, gets no events",
        linked.is_empty(),
        || format!("{linked:?}"),
    );
    for (what, path) in [
        (
            "a symbolic link to a file cannot be read",
            "/read?watch=tree&path=sub/link.txt",
        ),
        (
            "a path through a symbolic link to a folder cannot be read",
            "/read?watch=tree&path=hop/n.txt",
        ),
    ] {
        let got = run.observer.get(path);
        run.check_or(what, matches!(&got, Some((400 | 404, _))), || {
            format!("got {got:?}")
        });
    }

    sleep(hang_over.saturating_duration_since(Instant::now()));
    run.check(
        "a cancelled call does not go on running",
        !run.host.logged("observer: finished path=hang-1.txt"),
    );

    run.section("restarting");
    run.host.stop();
    run.check(
        "stopping the host unbinds the workload",
        run.host.logged("file-trigger: unbound workload"),
    );
    write(&drop_dir.join("while-down.txt"), "written while stopped\n");
    let resyncs_before = run.host.count("resync watch=drop reason=started");
    let log = run.host.log.clone();
    let (host, observer) = start(&wash, &workload, true, log);
    run.host = host;
    run.observer = observer;
    let restarted = wait_until(10, || {
        run.host.count("resync watch=drop reason=started") > resyncs_before
    });
    run.check(
        "a restarted plugin begins each watch with a started resync again",
        restarted,
    );
    pause(1_500);
    run.check(
        "a file written while stopped is not delivered, the resync stands for it",
        run.host.events_for("drop", "while-down.txt").is_empty(),
    );
    run.expect(
        "but the workload can find it with list",
        "/list?watch=drop",
        200,
        "while-down.txt",
    );
    write(&drop_dir.join("after.txt"), "after the restart\n");
    run.check(
        "files written after the restart are delivered",
        run.host
            .wait_for_event(10, |e| e.is("drop", "after.txt", "created")),
    );
    run.host.stop();

    let Run {
        host,
        passed,
        failed,
        ..
    } = run;
    assert!(
        failed.is_empty(),
        "{} of {} checks failed (host log kept at {}):\n  {}",
        failed.len(),
        passed + failed.len(),
        host.log.display(),
        failed.join("\n  ")
    );
    println!("PASS ({passed} checks)");
    let _ = fs::remove_file(&host.log);
    unlock(&locked);
    let _ = fs::remove_dir_all(&inbox);
}
