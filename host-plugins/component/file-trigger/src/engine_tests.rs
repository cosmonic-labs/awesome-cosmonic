use super::*;
use crate::spec::WatchDecl;

const W: &str = "w";

fn spec_with(settle_ms: u64, startup_scan: bool) -> Spec {
    Spec {
        watches: vec![WatchDecl {
            name: W.to_string(),
            path: "in".to_string(),
            patterns: vec!["*.pdf".to_string()],
        }],
        settle_ms,
        startup_scan,
        max_file_size: 1000,
        retry_max_attempts: 3,
        retry_backoff_ms: 100,
        ..Spec::default()
    }
}

/// A listing for watch `w`: (path, size, mtime).
fn ls(files: &[(&str, u64, u64)]) -> Vec<(String, Vec<FileStat>)> {
    let v = files
        .iter()
        .map(|(p, s, m)| FileStat {
            path: p.to_string(),
            size: *s,
            mtime: *m,
        })
        .collect();
    vec![(W.to_string(), v)]
}

fn hash_req(path: &str, size: u64) -> Action {
    Action::Hash(HashRequest {
        watch: W.to_string(),
        path: path.to_string(),
        size,
    })
}

fn expect_deliver(a: Option<Action>) -> FileEvent {
    match a {
        Some(Action::Deliver(e)) => e,
        other => panic!("expected Deliver, got {other:?}"),
    }
}

/// Drive a file from first sight to an in-flight event at `t = 0`.
fn deliver_first(e: &mut Engine, path: &str) -> FileEvent {
    assert!(e.tick(0, &ls(&[(path, 10, 1)])).is_empty());
    assert_eq!(
        e.tick(1000, &ls(&[(path, 10, 1)])),
        vec![hash_req(path, 10)]
    );
    expect_deliver(e.on_hashed(W, path, "h1"))
}

#[test]
fn file_is_hashed_then_delivered_after_settle() {
    let mut e = Engine::new(&spec_with(1000, true));
    assert!(e.tick(0, &ls(&[("a.pdf", 10, 1)])).is_empty());
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Settling));
    assert!(e.tick(999, &ls(&[("a.pdf", 10, 1)])).is_empty());
    assert_eq!(
        e.tick(1000, &ls(&[("a.pdf", 10, 1)])),
        vec![hash_req("a.pdf", 10)]
    );
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Hashing));
    // Not delivered until the hash is known; no second hash while one is pending.
    assert!(e.tick(1500, &ls(&[("a.pdf", 10, 1)])).is_empty());
    let ev = expect_deliver(e.on_hashed(W, "a.pdf", "abc"));
    assert_eq!(
        ev,
        FileEvent {
            id: "abc".into(),
            watch: W.into(),
            path: "a.pdf".into(),
            size: 10,
            attempt: 1,
            missed: 0
        }
    );
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::InFlight));
}

#[test]
fn file_still_being_written_is_not_delivered_early() {
    let mut e = Engine::new(&spec_with(1000, true));
    assert!(e.tick(0, &ls(&[("a.pdf", 10, 1)])).is_empty());
    // The size grows: the settle timer restarts each time.
    assert!(e.tick(800, &ls(&[("a.pdf", 20, 2)])).is_empty());
    assert!(e.tick(1600, &ls(&[("a.pdf", 30, 3)])).is_empty());
    // 1000 ms after the first sight but only 900 ms since the last change.
    assert!(e.tick(2500, &ls(&[("a.pdf", 30, 3)])).is_empty());
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Settling));
    // Now it has been unchanged for the full settle period.
    assert_eq!(
        e.tick(2600, &ls(&[("a.pdf", 30, 3)])),
        vec![hash_req("a.pdf", 30)]
    );
}

#[test]
fn same_size_but_new_mtime_also_restarts_settling() {
    let mut e = Engine::new(&spec_with(1000, true));
    assert!(e.tick(0, &ls(&[("a.pdf", 10, 1)])).is_empty());
    assert!(e.tick(900, &ls(&[("a.pdf", 10, 2)])).is_empty());
    assert!(e.tick(1800, &ls(&[("a.pdf", 10, 2)])).is_empty());
    assert_eq!(e.tick(1900, &ls(&[("a.pdf", 10, 2)])).len(), 1);
}

#[test]
fn files_not_matching_patterns_are_ignored() {
    let mut e = Engine::new(&spec_with(0, true));
    let acts = e.tick(
        0,
        &ls(&[
            ("notes.txt", 5, 1),
            ("dir/B.PDF", 5, 1),
            ("a.pdf.part", 5, 1),
        ]),
    );
    assert_eq!(acts, vec![hash_req("dir/B.PDF", 5)]);
    assert_eq!(e.state(W, "notes.txt"), None);
    assert_eq!(e.state(W, "a.pdf.part"), None);
}

#[test]
fn one_in_flight_event_per_file_and_changes_are_picked_up_afterwards() {
    let mut e = Engine::new(&spec_with(1000, true));
    let ev = deliver_first(&mut e, "a.pdf");
    assert_eq!(ev.attempt, 1);
    // While in flight nothing more is emitted for this path, even when it changes.
    assert!(e.tick(5000, &ls(&[("a.pdf", 10, 1)])).is_empty());
    assert!(e.tick(6000, &ls(&[("a.pdf", 99, 2)])).is_empty());
    assert!(e.tick(9000, &ls(&[("a.pdf", 99, 2)])).is_empty());
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::InFlight));
    // After the handler returns, the changed file settles again (already stable).
    e.on_result(W, "a.pdf", Outcome::Ok, 9100);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Settling));
    assert_eq!(
        e.tick(9200, &ls(&[("a.pdf", 99, 2)])),
        vec![hash_req("a.pdf", 99)]
    );
}

#[test]
fn another_file_in_the_same_watch_is_not_blocked() {
    let mut e = Engine::new(&spec_with(0, true));
    let acts = e.tick(0, &ls(&[("a.pdf", 1, 1), ("b.pdf", 2, 1)]));
    assert_eq!(acts, vec![hash_req("a.pdf", 1), hash_req("b.pdf", 2)]);
    expect_deliver(e.on_hashed(W, "a.pdf", "ha"));
    expect_deliver(e.on_hashed(W, "b.pdf", "hb"));
}

#[test]
fn processed_hashes_are_skipped() {
    let mut e = Engine::new(&spec_with(0, true));
    e.mark_processed(W, "seen");
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    assert_eq!(e.on_hashed(W, "a.pdf", "seen"), None);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Done));
    // A successful handling is remembered, also for a re-dropped copy.
    assert_eq!(e.tick(1, &ls(&[("b.pdf", 1, 1)])).len(), 1);
    let ev = expect_deliver(e.on_hashed(W, "b.pdf", "new"));
    e.on_result(W, &ev.path, Outcome::Ok, 2);
    assert_eq!(e.processed(W), vec!["new".to_string(), "seen".to_string()]);
    assert_eq!(e.tick(3, &ls(&[("b.pdf", 1, 1), ("c.pdf", 1, 1)])).len(), 1);
    assert_eq!(e.on_hashed(W, "c.pdf", "new"), None);
    assert_eq!(e.state(W, "b.pdf"), Some(FileState::Done));
}

#[test]
fn same_content_in_flight_under_another_name_is_not_delivered_twice() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1), ("b.pdf", 1, 1)])).len(), 2);
    expect_deliver(e.on_hashed(W, "a.pdf", "same"));
    assert_eq!(e.on_hashed(W, "b.pdf", "same"), None);
}

#[test]
fn retry_backs_off_with_the_same_id_then_fails() {
    let mut e = Engine::new(&spec_with(1000, true));
    let ev = deliver_first(&mut e, "a.pdf");
    let files = ls(&[("a.pdf", 10, 1)]);
    // Attempt 1 fails at t=2000; the first retry waits 100 ms.
    e.on_result(W, "a.pdf", Outcome::Retry, 2000);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Backoff));
    assert!(e.tick(2099, &files).is_empty());
    let ev2 = match e.tick(2100, &files).as_slice() {
        [Action::Deliver(x)] => x.clone(),
        other => panic!("expected one Deliver, got {other:?}"),
    };
    assert_eq!((ev2.id.as_str(), ev2.attempt), (ev.id.as_str(), 2));
    // Attempt 2 fails at t=3000; the second retry waits 200 ms (doubling).
    e.on_result(W, "a.pdf", Outcome::Retry, 3000);
    assert!(e.tick(3199, &files).is_empty());
    let ev3 = match e.tick(3200, &files).as_slice() {
        [Action::Deliver(x)] => x.clone(),
        other => panic!("expected one Deliver, got {other:?}"),
    };
    assert_eq!((ev3.id.as_str(), ev3.attempt), (ev.id.as_str(), 3));
    // Attempt 3 is the last (max-attempts = 3): the file is marked failed.
    e.on_result(W, "a.pdf", Outcome::Retry, 4000);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Failed));
    assert!(e.tick(10_000, &files).is_empty());
    assert_eq!(e.pending_missed(W), 1);
}

#[test]
fn failed_outcome_is_final_until_the_file_changes() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    expect_deliver(e.on_hashed(W, "a.pdf", "h"));
    e.on_result(W, "a.pdf", Outcome::Failed, 1);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Failed));
    assert_eq!(e.pending_missed(W), 0);
    assert!(e.tick(100, &ls(&[("a.pdf", 1, 1)])).is_empty());
    // New content: tried again.
    assert_eq!(
        e.tick(200, &ls(&[("a.pdf", 2, 2)])),
        vec![hash_req("a.pdf", 2)]
    );
}

#[test]
fn missed_events_are_counted_and_reported_once() {
    let mut e = Engine::new(&spec_with(0, true));
    // a.pdf exhausts its retries (max 3) and is given up.
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    expect_deliver(e.on_hashed(W, "a.pdf", "ha"));
    let files = ls(&[("a.pdf", 1, 1)]);
    let mut now = 0;
    for _ in 0..2 {
        e.on_result(W, "a.pdf", Outcome::Retry, now);
        now += 10_000;
        assert_eq!(e.tick(now, &files).len(), 1);
    }
    e.on_result(W, "a.pdf", Outcome::Retry, now);
    assert_eq!(e.pending_missed(W), 1);
    // b.pdf vanishes while waiting for its retry: also missed.
    let both = ls(&[("a.pdf", 1, 1), ("b.pdf", 1, 1)]);
    now += 10;
    assert_eq!(e.tick(now, &both).len(), 1);
    let ev_b = expect_deliver(e.on_hashed(W, "b.pdf", "hb"));
    assert_eq!(ev_b.missed, 1);
    assert_eq!(e.pending_missed(W), 0);
    e.on_result(W, "b.pdf", Outcome::Retry, now);
    now += 1;
    assert!(e.tick(now, &files).is_empty());
    assert_eq!(e.state(W, "b.pdf"), None);
    assert_eq!(e.pending_missed(W), 1);
    // The next delivery reports it, then the count starts over.
    now += 1;
    assert_eq!(
        e.tick(now, &ls(&[("a.pdf", 1, 1), ("c.pdf", 1, 1)])).len(),
        1
    );
    let ev = expect_deliver(e.on_hashed(W, "c.pdf", "hc"));
    assert_eq!(ev.missed, 1);
    assert_eq!(e.pending_missed(W), 0);
}

#[test]
fn startup_scan_true_delivers_files_present_at_start() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(
        e.tick(0, &ls(&[("old.pdf", 1, 1)])),
        vec![hash_req("old.pdf", 1)]
    );
}

#[test]
fn startup_scan_false_ignores_existing_files_but_not_new_or_changed_ones() {
    let mut e = Engine::new(&spec_with(0, false));
    assert!(e.tick(0, &ls(&[("old.pdf", 1, 1)])).is_empty());
    assert_eq!(e.state(W, "old.pdf"), Some(FileState::Ignored));
    assert!(e.tick(10, &ls(&[("old.pdf", 1, 1)])).is_empty());
    // A file that appears later is delivered.
    assert_eq!(
        e.tick(20, &ls(&[("old.pdf", 1, 1), ("new.pdf", 1, 1)])),
        vec![hash_req("new.pdf", 1)]
    );
    // An existing file that is rewritten is delivered too.
    assert_eq!(
        e.tick(30, &ls(&[("old.pdf", 5, 2), ("new.pdf", 1, 1)])),
        vec![hash_req("old.pdf", 5)]
    );
}

#[test]
fn oversized_files_are_ignored_until_they_shrink() {
    let mut e = Engine::new(&spec_with(0, true));
    assert!(e.tick(0, &ls(&[("big.pdf", 1001, 1)])).is_empty());
    assert_eq!(e.state(W, "big.pdf"), Some(FileState::Ignored));
    assert_eq!(e.tick(1, &ls(&[("big.pdf", 1000, 2)])).len(), 1);
}

#[test]
fn a_file_deleted_by_the_handler_still_records_its_result() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    expect_deliver(e.on_hashed(W, "a.pdf", "h"));
    assert!(e.tick(1, &ls(&[])).is_empty());
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::InFlight));
    e.on_result(W, "a.pdf", Outcome::Ok, 2);
    assert_eq!(e.state(W, "a.pdf"), None);
    assert_eq!(e.processed(W), vec!["h".to_string()]);
}

#[test]
fn a_change_while_hashing_discards_the_stale_hash() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    assert!(e.tick(1, &ls(&[("a.pdf", 2, 2)])).is_empty());
    assert_eq!(e.on_hashed(W, "a.pdf", "stale"), None);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Settling));
    assert_eq!(
        e.tick(2, &ls(&[("a.pdf", 2, 2)])),
        vec![hash_req("a.pdf", 2)]
    );
}

#[test]
fn hash_failure_marks_failed_and_counts_missed() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    e.on_hash_failed(W, "a.pdf");
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Failed));
    assert_eq!(e.pending_missed(W), 1);
    assert!(e.tick(1, &ls(&[("a.pdf", 1, 1)])).is_empty());
}

#[test]
fn watches_are_isolated_and_can_be_removed() {
    let mut e = Engine::new(&spec_with(0, true));
    e.add_watch("other", vec!["*".to_string()]);
    let listings = vec![
        (
            W.to_string(),
            vec![FileStat {
                path: "a.pdf".into(),
                size: 1,
                mtime: 1,
            }],
        ),
        (
            "other".to_string(),
            vec![FileStat {
                path: "a.pdf".into(),
                size: 1,
                mtime: 1,
            }],
        ),
        (
            "unknown".to_string(),
            vec![FileStat {
                path: "a.pdf".into(),
                size: 1,
                mtime: 1,
            }],
        ),
    ];
    assert_eq!(e.tick(0, &listings).len(), 2);
    // The same content is delivered once per watch.
    expect_deliver(e.on_hashed(W, "a.pdf", "h"));
    expect_deliver(e.on_hashed("other", "a.pdf", "h"));
    e.remove_watch("other");
    assert_eq!(e.state("other", "a.pdf"), None);
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::InFlight));
}

#[test]
fn watch_without_a_listing_is_left_untouched() {
    let mut e = Engine::new(&spec_with(0, true));
    assert_eq!(e.tick(0, &ls(&[("a.pdf", 1, 1)])).len(), 1);
    assert!(e.tick(1, &[]).is_empty());
    assert_eq!(e.state(W, "a.pdf"), Some(FileState::Hashing));
}
