//! The delivery rules of `cosmonic:file-trigger/handler`, checked against the
//! engine with made-up clocks and listings.

use super::*;
use crate::spec::Binding;

const W: &str = "workload-1";

fn binding(pairs: &[(&'static str, &'static str)]) -> Binding {
    Binding::parse_entries([pairs.iter().copied()]).unwrap()
}

/// One watch `a` on `/inbox`, scanned every 100ms, settled after 200ms, with
/// `extra` keys added or overriding those.
fn standard(extra: &[(&'static str, &'static str)]) -> Binding {
    let mut pairs: Vec<_> = [
        ("watch.a", "/inbox"),
        ("poll-interval", "100ms"),
        ("settle", "200ms"),
        ("retry.backoff", "50ms"),
    ]
    .into_iter()
    .filter(|(key, _)| !extra.iter().any(|(k, _)| k == key))
    .collect();
    pairs.extend_from_slice(extra);
    binding(&pairs)
}

fn fp(size: u64, tick: i64) -> Fingerprint {
    let stamp = Some(Stamp {
        seconds: tick,
        nanoseconds: 0,
    });
    Fingerprint {
        size,
        modified: stamp,
        changed: stamp,
    }
}

fn files(list: &[(&str, Fingerprint)]) -> Scan {
    Scan::Listed {
        files: list
            .iter()
            .map(|(path, fingerprint)| Seen {
                path: path.to_string(),
                fingerprint: *fingerprint,
            })
            .collect(),
        complete: true,
        unreadable: Vec::new(),
    }
}

/// A test driver: an engine, a clock, and the folder each watch shows.
struct Rig {
    engine: Engine,
    now: u64,
}

impl Rig {
    fn new(binding: Binding) -> Self {
        let mut engine = Engine::new(0xabc);
        engine.bind(W, binding, true, 0);
        Self { engine, now: 0 }
    }

    /// Run every due scan with `scan`, then return what the engine delivers.
    fn step(&mut self, scan: &Scan) -> Vec<Dispatch> {
        for job in self.engine.due_scans(self.now) {
            self.engine.observe(&job, self.now, scan.clone());
        }
        self.engine.poll(self.now)
    }

    /// Advance the clock by `ms` and step.
    fn after(&mut self, ms: u64, scan: &Scan) -> Vec<Dispatch> {
        self.now += ms;
        self.step(scan)
    }

    fn finish(&mut self, dispatch: &Dispatch, outcome: Outcome) -> Completion {
        self.engine.complete(dispatch, outcome, self.now)
    }

    /// Start watching with `scan` as the first listing and answer the
    /// `started` resync, returning whatever follows it.
    fn started(&mut self, scan: &Scan) -> Vec<Dispatch> {
        let first = self.step(scan);
        assert_eq!(
            first.len(),
            1,
            "expected only the started resync: {first:?}"
        );
        assert_eq!(first[0].body, Body::Resync(Reason::Started));
        assert_eq!(self.finish(&first[0], Outcome::Handled), Completion::Done);
        self.engine.poll(self.now)
    }
}

fn change(dispatch: &Dispatch) -> (&str, Change) {
    match &dispatch.body {
        Body::Change { path, change } => (path.as_str(), *change),
        other => panic!("expected a change, got {other:?}"),
    }
}

#[test]
fn watching_begins_with_a_started_resync_and_records_existing_files() {
    let mut rig = Rig::new(standard(&[]));
    let existing = files(&[("old.txt", fp(1, 1))]);
    assert!(rig.started(&existing).is_empty());
    // Existing files were recorded as delivered: nothing follows.
    assert!(rig.after(1_000, &existing).is_empty());
}

#[test]
fn initial_existing_delivers_present_files_as_created() {
    let mut rig = Rig::new(standard(&[("initial", "existing")]));
    let existing = files(&[("old.txt", fp(1, 1))]);
    assert!(rig.started(&existing).is_empty(), "not settled yet");
    let out = rig.after(200, &existing);
    assert_eq!(out.len(), 1);
    assert_eq!(change(&out[0]), ("old.txt", Change::Created(fp(1, 1))));
}

#[test]
fn changes_wait_for_the_started_resync_to_be_answered() {
    let mut rig = Rig::new(standard(&[("initial", "existing"), ("settle", "0s")]));
    let scan = files(&[("a.txt", fp(1, 1))]);
    let out = rig.step(&scan);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].body, Body::Resync(Reason::Started));
    // Still unanswered: no change goes out.
    assert!(rig.after(500, &scan).is_empty());
    // A retried resync keeps holding changes back.
    assert!(matches!(
        rig.finish(&out[0], Outcome::Retry),
        Completion::RetryIn(50)
    ));
    let again = rig.after(100, &scan);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, out[0].id);
    assert_eq!(again[0].attempt, 2);
    rig.finish(&again[0], Outcome::Failed);
    let out = rig.engine.poll(rig.now);
    assert_eq!(out.len(), 1);
    assert_eq!(change(&out[0]).0, "a.txt");
}

#[test]
fn a_new_file_is_delivered_once_it_settles() {
    let mut rig = Rig::new(standard(&[]));
    assert!(rig.started(&files(&[])).is_empty());
    let scan = files(&[("new.csv", fp(10, 5))]);
    assert!(rig.after(100, &scan).is_empty(), "first seen");
    assert!(rig.after(100, &scan).is_empty(), "100ms stable");
    let out = rig.after(100, &scan);
    assert_eq!(out.len(), 1, "200ms stable");
    assert_eq!(change(&out[0]), ("new.csv", Change::Created(fp(10, 5))));
    assert_eq!(out[0].attempt, 1);
    assert_eq!(rig.finish(&out[0], Outcome::Handled), Completion::Done);
    assert!(rig.after(1_000, &scan).is_empty(), "delivered once");
}

#[test]
fn a_file_still_being_written_is_not_delivered_early() {
    let mut rig = Rig::new(standard(&[]));
    rig.started(&files(&[]));
    for size in 1..10 {
        let out = rig.after(100, &files(&[("growing.bin", fp(size, size as i64))]));
        assert!(out.is_empty(), "delivered at size {size}");
    }
    let done = files(&[("growing.bin", fp(9, 9))]);
    assert!(rig.after(100, &done).is_empty());
    let out = rig.after(100, &done);
    assert_eq!(change(&out[0]), ("growing.bin", Change::Created(fp(9, 9))));
}

#[test]
fn settle_is_confirmed_by_a_scan_not_only_by_time() {
    let mut rig = Rig::new(standard(&[]));
    rig.started(&files(&[]));
    let scan = files(&[("x", fp(1, 1))]);
    rig.after(100, &scan);
    // Polling long after, without a new scan, delivers nothing: the last scan
    // saw the file only once.
    rig.now += 10_000;
    assert!(rig.engine.poll(rig.now).is_empty());
}

#[test]
fn zero_settle_delivers_on_first_sight() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[]));
    let out = rig.after(100, &files(&[("x", fp(1, 1))]));
    assert_eq!(change(&out[0]), ("x", Change::Created(fp(1, 1))));
}

#[test]
fn changes_between_deliveries_combine() {
    let mut rig = Rig::new(standard(&[]));
    rig.started(&files(&[("kept", fp(1, 1))]));

    // Created then modified before settling: one `created`, newest state.
    rig.after(100, &files(&[("kept", fp(1, 1)), ("new", fp(1, 2))]));
    rig.after(100, &files(&[("kept", fp(1, 1)), ("new", fp(2, 3))]));
    rig.after(100, &files(&[("kept", fp(1, 1)), ("new", fp(2, 3))]));
    let out = rig.after(100, &files(&[("kept", fp(1, 1)), ("new", fp(2, 3))]));
    assert_eq!(out.len(), 1);
    assert_eq!(change(&out[0]), ("new", Change::Created(fp(2, 3))));
    rig.finish(&out[0], Outcome::Handled);

    // Created then deleted before settling: nothing.
    rig.after(
        100,
        &files(&[("kept", fp(1, 1)), ("new", fp(2, 3)), ("blip", fp(1, 4))]),
    );
    for _ in 0..5 {
        let out = rig.after(100, &files(&[("kept", fp(1, 1)), ("new", fp(2, 3))]));
        assert!(out.is_empty(), "{out:?}");
    }

    // Deleted then created again: `modified`.
    rig.after(100, &files(&[("new", fp(2, 3))]));
    rig.after(100, &files(&[("kept", fp(1, 9)), ("new", fp(2, 3))]));
    rig.after(100, &files(&[("kept", fp(1, 9)), ("new", fp(2, 3))]));
    let out = rig.after(100, &files(&[("kept", fp(1, 9)), ("new", fp(2, 3))]));
    assert_eq!(out.len(), 1);
    assert_eq!(change(&out[0]), ("kept", Change::Modified(fp(1, 9))));
}

#[test]
fn a_deletion_is_delivered_once_settled() {
    let mut rig = Rig::new(standard(&[]));
    rig.started(&files(&[("gone", fp(1, 1))]));
    let empty = files(&[]);
    assert!(rig.after(100, &empty).is_empty());
    assert!(rig.after(100, &empty).is_empty());
    let out = rig.after(100, &empty);
    assert_eq!(change(&out[0]), ("gone", Change::Deleted));
    rig.finish(&out[0], Outcome::Handled);
    assert!(rig.after(1_000, &empty).is_empty());
}

#[test]
fn a_rename_is_a_deletion_and_a_creation() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[("before", fp(1, 1))]));
    let mut out = rig.after(100, &files(&[("after", fp(1, 2))]));
    out.sort_by(|a, b| change(a).0.cmp(change(b).0));
    assert_eq!(change(&out[0]), ("after", Change::Created(fp(1, 2))));
    assert_eq!(change(&out[1]), ("before", Change::Deleted));
}

#[test]
fn a_missing_folder_deletes_its_files_and_a_failing_one_changes_nothing() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[("a", fp(1, 1))]));

    let job = |rig: &mut Rig| {
        rig.now += 100;
        rig.engine.due_scans(rig.now).remove(0)
    };
    let j = job(&mut rig);
    let observed = rig
        .engine
        .observe(&j, rig.now, Scan::Failed("EACCES".into()));
    assert_eq!(observed.failed.as_deref(), Some("EACCES"));
    assert!(
        rig.engine.poll(rig.now).is_empty(),
        "a failed scan is no deletion"
    );
    let j = job(&mut rig);
    let observed = rig
        .engine
        .observe(&j, rig.now, Scan::Failed("EACCES".into()));
    assert_eq!(observed.failed, None, "reported once");
    let j = job(&mut rig);
    let observed = rig.engine.observe(&j, rig.now, Scan::Missing);
    assert!(observed.recovered);
    let out = rig.engine.poll(rig.now);
    assert_eq!(change(&out[0]), ("a", Change::Deleted));
}

#[test]
fn one_event_per_path_at_a_time_with_one_follow_up() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[]));
    let out = rig.after(100, &files(&[("f", fp(1, 1))]));
    let first = out[0].clone();
    // The file changes three times while the handler runs.
    for tick in 2..5 {
        assert!(
            rig.after(100, &files(&[("f", fp(tick, tick as i64))]))
                .is_empty()
        );
    }
    rig.finish(&first, Outcome::Handled);
    let out = rig.engine.poll(rig.now);
    assert_eq!(out.len(), 1);
    assert_eq!(change(&out[0]), ("f", Change::Modified(fp(4, 4))));
    assert_ne!(out[0].id, first.id);
}

#[test]
fn retries_keep_the_id_and_back_off() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("retry.max-attempts", "3")]));
    rig.started(&files(&[]));
    let scan = files(&[("f", fp(1, 1))]);
    let first = rig.after(100, &scan).remove(0);
    assert_eq!(rig.finish(&first, Outcome::Retry), Completion::RetryIn(50));
    assert!(rig.engine.poll(rig.now + 49).is_empty());
    let second = rig.after(50, &scan).remove(0);
    assert_eq!((second.id.as_str(), second.attempt), (first.id.as_str(), 2));
    assert_eq!(
        rig.finish(&second, Outcome::Retry),
        Completion::RetryIn(100)
    );
    let third = rig.after(100, &scan).remove(0);
    assert_eq!(third.attempt, 3);
    assert_eq!(rig.finish(&third, Outcome::Retry), Completion::Exhausted);
    // Given up: the state counts as delivered.
    assert!(rig.after(1_000, &scan).is_empty());
    // A later change is delivered as usual.
    let out = rig.after(100, &files(&[("f", fp(2, 2))]));
    assert_eq!(change(&out[0]), ("f", Change::Modified(fp(2, 2))));
}

#[test]
fn a_change_during_a_retry_wait_replaces_the_retry() {
    let mut rig = Rig::new(standard(&[("retry.backoff", "1s")]));
    rig.started(&files(&[]));
    let scan = files(&[("f", fp(1, 1))]);
    for _ in 0..2 {
        rig.after(100, &scan);
    }
    let first = rig.after(100, &scan).remove(0);
    rig.finish(&first, Outcome::Retry);
    let newer = files(&[("f", fp(2, 2))]);
    rig.after(100, &newer);
    // Not settled yet, and the retry is not due.
    assert!(rig.after(100, &newer).is_empty());
    // Due, but the path changed: the newest state is delivered instead, under
    // a new id, still as `created` since nothing was delivered yet.
    let out = rig.after(1_000, &newer);
    assert_eq!(out.len(), 1);
    assert_eq!(change(&out[0]), ("f", Change::Created(fp(2, 2))));
    assert_ne!(out[0].id, first.id);
    assert_eq!(out[0].attempt, 1);
}

#[test]
fn a_failed_event_is_not_redelivered_until_the_path_changes() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[]));
    let scan = files(&[("f", fp(1, 1))]);
    let out = rig.after(100, &scan);
    assert_eq!(rig.finish(&out[0], Outcome::Failed), Completion::Done);
    assert!(rig.after(1_000, &scan).is_empty());
    assert_eq!(rig.after(100, &files(&[])).len(), 1);
}

#[test]
fn an_unreachable_workload_loses_nothing() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[]));
    let first = rig.after(100, &files(&[("f", fp(1, 1)), ("g", fp(1, 1))]));
    assert_eq!(first.len(), 2);
    assert_eq!(
        rig.finish(&first[0], Outcome::Undeliverable),
        Completion::Blocked { first: true }
    );
    assert_eq!(
        rig.finish(&first[1], Outcome::Undeliverable),
        Completion::Blocked { first: false }
    );
    // Blocked for a poll interval; meanwhile `f` is deleted.
    let later = files(&[("g", fp(1, 1))]);
    assert!(rig.engine.poll(rig.now + 50).is_empty());
    let out = rig.after(100, &later);
    // `g` is retried with the same id and attempt; `f`, created and deleted
    // while undelivered, has nothing left to say.
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(change(&out[0]).0, "g");
    assert_eq!(
        (out[0].id.as_str(), out[0].attempt),
        (first[1].id.as_str(), 1)
    );
    assert_eq!(rig.finish(&out[0], Outcome::Handled), Completion::Done);
}

#[test]
fn deliveries_stay_within_max_in_flight() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("max-in-flight", "2")]));
    rig.started(&files(&[]));
    let many: Vec<(String, Fingerprint)> = (0..5).map(|i| (format!("f{i}"), fp(1, 1))).collect();
    let refs: Vec<(&str, Fingerprint)> = many.iter().map(|(p, f)| (p.as_str(), *f)).collect();
    let scan = files(&refs);
    let out = rig.after(100, &scan);
    assert_eq!(out.len(), 2);
    assert!(rig.after(100, &scan).is_empty(), "both still in flight");
    rig.finish(&out[0], Outcome::Handled);
    assert_eq!(rig.engine.poll(rig.now).len(), 1);
}

#[test]
fn an_overflowing_folder_resyncs_once_and_infers_no_deletions() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[("a", fp(1, 1)), ("b", fp(1, 1))]));
    let partial = Scan::Listed {
        files: vec![Seen {
            path: "a".into(),
            fingerprint: fp(1, 1),
        }],
        complete: false,
        unreadable: Vec::new(),
    };
    let out = rig.after(100, &partial);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].body, Body::Resync(Reason::Overflow));
    rig.finish(&out[0], Outcome::Handled);
    assert!(
        rig.after(100, &partial).is_empty(),
        "no second overflow, no deletion of b"
    );
    // Back under the limit, then over again: a second overflow.
    assert!(
        rig.after(100, &files(&[("a", fp(1, 1)), ("b", fp(1, 1))]))
            .is_empty()
    );
    let out = rig.after(100, &partial);
    assert_eq!(out[0].body, Body::Resync(Reason::Overflow));
}

#[test]
fn rebinding_keeps_unchanged_watches_and_restarts_changed_ones() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[]));
    let pending = rig.after(100, &files(&[("f", fp(1, 1))])).remove(0);

    // Same watch, different workload setting: state kept, no resync.
    let report = rig.engine.bind(
        W,
        standard(&[("settle", "0s"), ("max-in-flight", "4")]),
        true,
        rig.now,
    );
    assert_eq!(report.kept, ["a"]);
    assert_eq!(rig.finish(&pending, Outcome::Handled), Completion::Done);

    // A changed watch starts over, and results for the old one are stale.
    let pending = rig.after(100, &files(&[("f", fp(2, 2))])).remove(0);
    let report = rig.engine.bind(
        W,
        standard(&[("settle", "0s"), ("include.a", "*.csv")]),
        true,
        rig.now,
    );
    assert_eq!(report.started, ["a"]);
    assert_eq!(rig.finish(&pending, Outcome::Handled), Completion::Stale);
    let out = rig.step(&files(&[]));
    assert_eq!(out[0].body, Body::Resync(Reason::Started));

    // A dropped watch is reported.
    let report = rig.engine.bind(W, binding(&[]), true, rig.now);
    assert_eq!(report.dropped, ["a"]);
}

#[test]
fn unbinding_forgets_the_workload() {
    let mut rig = Rig::new(standard(&[]));
    let out = rig.step(&files(&[]));
    assert!(rig.engine.unbind(W));
    assert!(!rig.engine.unbind(W));
    assert_eq!(rig.finish(&out[0], Outcome::Handled), Completion::Stale);
    assert_eq!(rig.engine.next_wake(rig.now), None);
}

#[test]
fn ids_are_unique_and_carry_the_namespace() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[]));
    let out = rig.after(100, &files(&[("a", fp(1, 1)), ("b", fp(1, 1))]));
    assert_ne!(out[0].id, out[1].id);
    assert!(out[0].id.starts_with(&format!("{:032x}-", 0xabc)));
}

#[test]
fn next_wake_follows_scans_and_retries() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("retry.backoff", "30ms")]));
    assert_eq!(rig.engine.next_wake(0), Some(0), "first scan due now");
    rig.started(&files(&[]));
    assert_eq!(rig.engine.next_wake(rig.now), Some(100));
    let out = rig.after(100, &files(&[("f", fp(1, 1))]));
    rig.finish(&out[0], Outcome::Retry);
    assert_eq!(rig.engine.next_wake(rig.now), Some(30));
    // A scan out does not count as due.
    let jobs = rig.engine.due_scans(rig.now + 100);
    assert_eq!(jobs.len(), 1);
    assert_eq!(rig.engine.next_wake(rig.now), Some(30));
}

#[test]
fn reader_access_follows_the_binding() {
    let mut engine = Engine::new(1);
    assert_eq!(
        engine.reader_watch(W, "a").unwrap_err(),
        ReaderDenied::AccessDenied
    );
    engine.bind(W, standard(&[]), false, 0);
    assert_eq!(
        engine.reader_watch(W, "a").unwrap_err(),
        ReaderDenied::AccessDenied
    );
    engine.bind(W, standard(&[("max-entries", "7")]), true, 0);
    assert_eq!(
        engine.reader_watch(W, "b").unwrap_err(),
        ReaderDenied::UnknownWatch
    );
    let (spec, max_entries) = engine.reader_watch(W, "a").unwrap();
    assert_eq!(spec.folder, "/inbox");
    assert_eq!(max_entries, 7);
}

#[test]
fn workloads_are_isolated() {
    let mut engine = Engine::new(1);
    engine.bind("one", standard(&[("settle", "0s")]), true, 0);
    engine.bind("two", standard(&[("settle", "0s")]), true, 0);
    let jobs = engine.due_scans(0);
    assert_eq!(jobs.len(), 2);
    for job in &jobs {
        let scan = if job.workload == "one" {
            files(&[("mine", fp(1, 1))])
        } else {
            files(&[])
        };
        engine.observe(job, 0, scan);
    }
    let started = engine.poll(0);
    assert_eq!(started.len(), 2);
    for dispatch in &started {
        engine.complete(dispatch, Outcome::Handled, 0);
    }
    let jobs = engine.due_scans(100);
    for job in &jobs {
        let scan = if job.workload == "two" {
            files(&[("theirs", fp(1, 1))])
        } else {
            files(&[("mine", fp(1, 1))])
        };
        engine.observe(job, 100, scan);
    }
    let out = engine.poll(100);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].workload, "two");
    assert_eq!(change(&out[0]).0, "theirs");
}

#[test]
fn an_unreadable_subfolder_freezes_only_itself() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("recursive.a", "true")]));
    rig.started(&files(&[("sub/old", fp(1, 1)), ("top", fp(1, 1))]));
    let locked = |list: &[(&str, Fingerprint)]| {
        let Scan::Listed { files, .. } = files(list) else {
            unreachable!()
        };
        Scan::Listed {
            files,
            complete: true,
            unreadable: vec!["sub".into()],
        }
    };

    rig.now += 100;
    let job = rig.engine.due_scans(rig.now).remove(0);
    let observed = rig.engine.observe(
        &job,
        rig.now,
        locked(&[("top", fp(1, 1)), ("new", fp(1, 1))]),
    );
    assert_eq!(observed.unreadable, ["sub"]);
    assert!(observed.failed.is_none());
    let out = rig.engine.poll(rig.now);
    assert_eq!(out.len(), 1, "nothing under sub is concluded gone: {out:?}");
    assert_eq!(change(&out[0]), ("new", Change::Created(fp(1, 1))));
    rig.finish(&out[0], Outcome::Handled);

    rig.now += 100;
    let job = rig.engine.due_scans(rig.now).remove(0);
    let observed = rig.engine.observe(
        &job,
        rig.now,
        locked(&[("top", fp(1, 1)), ("new", fp(1, 1))]),
    );
    assert!(observed.unreadable.is_empty(), "reported once");

    // Readable again, and the file there is gone after all.
    rig.now += 100;
    let job = rig.engine.due_scans(rig.now).remove(0);
    let observed = rig.engine.observe(
        &job,
        rig.now,
        files(&[("top", fp(1, 1)), ("new", fp(1, 1))]),
    );
    assert_eq!(observed.readable_again, ["sub"]);
    let out = rig.engine.poll(rig.now);
    assert_eq!(change(&out[0]), ("sub/old", Change::Deleted));
}

#[test]
fn an_unreadable_file_is_not_a_deletion() {
    let mut rig = Rig::new(standard(&[("settle", "0s")]));
    rig.started(&files(&[("secret", fp(1, 1)), ("secret2", fp(1, 1))]));
    let scan = Scan::Listed {
        files: Vec::new(),
        complete: true,
        unreadable: vec!["secret".into()],
    };
    let out = rig.after(100, &scan);
    // `secret2` only starts with the unreadable name; it is not under it.
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(change(&out[0]), ("secret2", Change::Deleted));
}

#[test]
fn a_timed_out_call_counts_as_retry() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("retry.max-attempts", "2")]));
    rig.started(&files(&[]));
    let scan = files(&[("f", fp(1, 1))]);
    let first = rig.after(100, &scan).remove(0);
    assert_eq!(
        rig.finish(&first, Outcome::TimedOut),
        Completion::RetryIn(50)
    );
    let second = rig.after(50, &scan).remove(0);
    assert_eq!((second.id.as_str(), second.attempt), (first.id.as_str(), 2));
    assert_eq!(
        rig.finish(&second, Outcome::TimedOut),
        Completion::Exhausted
    );
    assert!(rig.after(1_000, &scan).is_empty());
}

#[test]
fn a_timed_out_started_resync_releases_the_watch() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("retry.max-attempts", "1")]));
    let resync = rig.step(&files(&[])).remove(0);
    assert_eq!(
        rig.finish(&resync, Outcome::TimedOut),
        Completion::Exhausted
    );
    let out = rig.after(100, &files(&[("f", fp(1, 1))]));
    assert_eq!(change(&out[0]), ("f", Change::Created(fp(1, 1))));
}

/// Two watches, `busy` with many files and `quiet` with one.
fn two_watches(engine: &mut Engine, now: u64, busy: &Scan, quiet: &Scan) -> Vec<Dispatch> {
    for job in engine.due_scans(now) {
        let scan = if job.watch == "busy" { busy } else { quiet };
        engine.observe(&job, now, scan.clone());
    }
    engine.poll(now)
}

#[test]
fn watches_take_turns_when_slots_are_short() {
    let mut engine = Engine::new(1);
    engine.bind(
        W,
        binding(&[
            ("watch.busy", "/inbox/busy"),
            ("watch.quiet", "/inbox/quiet"),
            ("poll-interval", "100ms"),
            ("settle", "0s"),
            ("max-in-flight", "1"),
        ]),
        true,
        0,
    );
    let empty = files(&[]);
    // Answer both started resyncs, one slot at a time.
    for now in [0, 1] {
        let out = two_watches(&mut engine, now, &empty, &empty);
        assert_eq!(out.len(), 1);
        engine.complete(&out[0], Outcome::Handled, now);
    }
    let busy = files(&[("a", fp(1, 1)), ("b", fp(1, 1)), ("c", fp(1, 1))]);
    let quiet = files(&[("q", fp(1, 1))]);
    let mut order = Vec::new();
    for now in 100..104 {
        let out = two_watches(&mut engine, now, &busy, &quiet);
        assert_eq!(out.len(), 1, "{out:?}");
        order.push(format!("{}/{}", out[0].watch, change(&out[0]).0));
        engine.complete(&out[0], Outcome::Handled, now);
    }
    assert_eq!(
        order[..2].iter().filter(|s| s.starts_with("quiet")).count(),
        1,
        "{order:?}"
    );
}

#[test]
fn paths_take_turns_when_slots_are_short() {
    let mut rig = Rig::new(standard(&[("settle", "0s"), ("max-in-flight", "1")]));
    rig.started(&files(&[]));
    let out = rig.after(100, &files(&[("a", fp(1, 1)), ("b", fp(1, 1))]));
    assert_eq!(change(&out[0]).0, "a");
    rig.finish(&out[0], Outcome::Handled);
    // `a` changes again at once, but `b` has waited longer.
    let out = rig.after(100, &files(&[("a", fp(2, 2)), ("b", fp(1, 1))]));
    assert_eq!(change(&out[0]).0, "b", "{out:?}");
    rig.finish(&out[0], Outcome::Handled);
    let out = rig.engine.poll(rig.now);
    assert_eq!(change(&out[0]), ("a", Change::Modified(fp(2, 2))));
}

#[test]
fn several_free_slots_are_shared_between_watches() {
    let mut engine = Engine::new(1);
    engine.bind(
        W,
        binding(&[
            ("watch.busy", "/inbox/busy"),
            ("watch.quiet", "/inbox/quiet"),
            ("poll-interval", "100ms"),
            ("settle", "0s"),
            ("max-in-flight", "2"),
        ]),
        true,
        0,
    );
    let empty = files(&[]);
    for dispatch in two_watches(&mut engine, 0, &empty, &empty) {
        engine.complete(&dispatch, Outcome::Handled, 0);
    }
    let busy = files(&[("a", fp(1, 1)), ("b", fp(1, 1)), ("c", fp(1, 1))]);
    let quiet = files(&[("q", fp(1, 1))]);
    let out = two_watches(&mut engine, 100, &busy, &quiet);
    let watches: BTreeSet<&str> = out.iter().map(|d| d.watch.as_str()).collect();
    assert_eq!(watches, BTreeSet::from(["busy", "quiet"]), "{out:?}");
}
