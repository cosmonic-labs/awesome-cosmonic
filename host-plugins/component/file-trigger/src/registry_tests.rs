use super::*;
use crate::engine::FileState;

fn cfg(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn spec(pairs: &[(&str, &str)]) -> Spec {
    Spec::from_config(&cfg(pairs)).expect("valid test config")
}

fn pdf(path: &str, size: u64) -> FileStat {
    FileStat {
        path: path.to_string(),
        size,
        mtime: 1,
    }
}

#[test]
fn bind_declares_watches_and_unbind_forgets_them() {
    let mut reg = Registry::new();
    reg.bind(
        "w1",
        spec(&[("watch.inbox", "inbox"), ("pattern.inbox", "*.pdf")]),
        false,
        0,
    );
    let held = reg.list("w1");
    assert_eq!(held.len(), 1);
    assert!(held[0].declared);
    assert_eq!(held[0].path, "inbox");
    assert!(reg.unbind("w1"));
    assert!(reg.list("w1").is_empty());
    assert!(!reg.unbind("w1"));
}

#[test]
fn workloads_are_isolated() {
    let mut reg = Registry::new();
    reg.bind("a", spec(&[("watch.in", "x")]), true, 0);
    reg.bind("b", spec(&[]), true, 0);
    assert!(reg.register("b", "in", "y", &[], 0).unwrap());
    assert_eq!(reg.list("a")[0].path, "x");
    assert_eq!(reg.list("b")[0].path, "y");
    // `b` cannot unregister or replace what `a` declared, and `a`'s watch is
    // not visible from `b`.
    assert_eq!(reg.folder_of("b", "in").as_deref(), Some("y"));
    assert_eq!(reg.folder_of("a", "in").as_deref(), Some("x"));
}

#[test]
fn register_needs_a_grant_and_respects_the_limit() {
    let mut reg = Registry::new();
    reg.bind("ro", spec(&[]), false, 0);
    assert_eq!(
        reg.register("ro", "a", "p", &[], 0),
        Err(RegisterError::AccessDenied)
    );
    assert_eq!(
        reg.register("nobody", "a", "p", &[], 0),
        Err(RegisterError::AccessDenied)
    );

    reg.bind(
        "rw",
        spec(&[("watch.d", "decl"), ("max-registrations", "1")]),
        true,
        0,
    );
    assert_eq!(reg.register("rw", "a", "p", &[], 0), Ok(true));
    assert_eq!(reg.register("rw", "a", "p", &[], 0), Ok(false));
    assert_eq!(reg.register("rw", "a", "q", &[], 0), Ok(true));
    assert_eq!(
        reg.register("rw", "b", "p", &[], 0),
        Err(RegisterError::LimitExceeded)
    );
    // Declared watches do not count, and cannot be replaced or removed.
    assert_eq!(
        reg.register("rw", "d", "p", &[], 0),
        Err(RegisterError::AccessDenied)
    );
    assert_eq!(reg.unregister("rw", "d"), Err(RegisterError::AccessDenied));
    assert_eq!(reg.unregister("rw", "a"), Ok(true));
    assert_eq!(reg.unregister("rw", "a"), Ok(false));
}

#[test]
fn register_validates_name_path_and_patterns() {
    let mut reg = Registry::new();
    reg.bind("w", spec(&[]), true, 0);
    assert!(matches!(
        reg.register("w", "", "p", &[], 0),
        Err(RegisterError::InvalidName(_))
    ));
    assert!(matches!(
        reg.register("w", "a b", "p", &[], 0),
        Err(RegisterError::InvalidName(_))
    ));
    assert!(matches!(
        reg.register("w", "a", "/abs", &[], 0),
        Err(RegisterError::InvalidSpec(_))
    ));
    assert!(matches!(
        reg.register("w", "a", "../up", &[], 0),
        Err(RegisterError::InvalidSpec(_))
    ));
    let bad = vec!["[a]".to_string()];
    assert!(matches!(
        reg.register("w", "a", "p", &bad, 0),
        Err(RegisterError::InvalidSpec(_))
    ));
    // An empty pattern list means every file.
    assert_eq!(reg.register("w", "a", "p", &[], 0), Ok(true));
    assert_eq!(reg.list("w")[0].patterns, vec!["*".to_string()]);
}

#[test]
fn due_follows_the_poll_interval() {
    let mut reg = Registry::new();
    reg.bind(
        "w",
        spec(&[("watch.in", "inbox"), ("poll-interval", "1s")]),
        false,
        10,
    );
    assert!(reg.due(9).is_empty());
    let plans = reg.due(10);
    assert_eq!(plans.len(), 1);
    assert_eq!(
        plans[0].watches,
        vec![("in".to_string(), "inbox".to_string())]
    );
    assert!(reg.due(500).is_empty());
    assert_eq!(reg.next_wake_ms(500), Some(510));
    assert_eq!(reg.due(1010).len(), 1);
    assert_eq!(Registry::new().next_wake_ms(0), None);
}

#[test]
fn a_file_goes_from_listing_to_delivery_to_done() {
    let mut reg = Registry::new();
    reg.bind(
        "w",
        spec(&[
            ("watch.in", "inbox"),
            ("pattern.in", "*.pdf"),
            ("settle", "2s"),
        ]),
        false,
        0,
    );
    let listed = vec![("in".to_string(), vec![pdf("a.pdf", 5), pdf("b.txt", 5)])];
    assert!(reg.tick("w", 0, &listed, &[]).0.is_empty());
    let (actions, _) = reg.tick("w", 2000, &listed, &[]);
    assert_eq!(actions.len(), 1);
    let Action::Hash(req) = &actions[0] else {
        panic!("expected a hash request")
    };
    assert_eq!(req.path, "a.pdf");
    let event = reg
        .on_hashed("w", "in", "a.pdf", "sha256:00")
        .expect("delivery");
    assert_eq!((event.id.as_str(), event.attempt), ("sha256:00", 1));
    reg.on_result("w", "in", "a.pdf", Outcome::Ok, 2100);
    let tenant = &reg.tenants["w"];
    assert_eq!(tenant.engine.state("in", "a.pdf"), Some(FileState::Done));
}

#[test]
fn unreadable_folders_are_reported_once() {
    let mut reg = Registry::new();
    reg.bind("w", spec(&[("watch.in", "inbox")]), false, 0);
    let failed = vec!["in".to_string()];
    assert_eq!(reg.tick("w", 0, &[], &failed).1, failed);
    assert!(reg.tick("w", 1, &[], &failed).1.is_empty());
    let listed = vec![("in".to_string(), Vec::new())];
    assert!(reg.tick("w", 2, &listed, &[]).1.is_empty());
    assert_eq!(reg.tick("w", 3, &[], &failed).1, failed);
}

#[test]
fn fs_path_joins_folder_and_entry() {
    assert_eq!(fs_path(".", "a.pdf"), "a.pdf");
    assert_eq!(fs_path("inbox", "a.pdf"), "inbox/a.pdf");
    assert_eq!(fs_path("in/box", "sub/a.pdf"), "in/box/sub/a.pdf");
}

fn id(n: usize) -> String {
    format!("sha256:{n:064x}")
}

#[test]
fn loaded_state_is_fed_to_the_engine_and_saved_after_a_delivery() {
    let mut reg = Registry::new();
    reg.bind(
        "w",
        spec(&[("watch.in", "inbox"), ("startup-scan", "true")]),
        false,
        0,
    );
    assert!(reg.needs_state_load("w", "in"));
    assert!(!reg.needs_state_load("w", "other"));
    reg.state_loaded("w", "in", &[id(1), id(2)]);
    assert!(!reg.needs_state_load("w", "in"));
    // Nothing delivered yet: nothing to save.
    assert_eq!(reg.take_state_to_save("w", "in"), None);

    // A file whose content was handled before the restart is skipped.
    let listed = vec![("in".to_string(), vec![pdf("a.pdf", 10), pdf("b.pdf", 10)])];
    reg.tick("w", 0, &listed, &[]);
    let actions = reg.tick("w", 5_000, &listed, &[]).0;
    assert_eq!(actions.len(), 2);
    assert!(reg.on_hashed("w", "in", "a.pdf", &id(1)).is_none());
    let event = reg
        .on_hashed("w", "in", "b.pdf", &id(3))
        .expect("new content is delivered");
    assert_eq!(event.id, id(3));
    assert_eq!(reg.take_state_to_save("w", "in"), None);

    reg.on_result("w", "in", "b.pdf", Outcome::Ok, 5_001);
    let saved = reg
        .take_state_to_save("w", "in")
        .expect("dirty after a delivery");
    assert_eq!(state::decode(&saved), vec![id(1), id(2), id(3)]);
    // Once per delivery, and again after a failed save.
    assert_eq!(reg.take_state_to_save("w", "in"), None);
    reg.state_dirty("w", "in");
    assert!(reg.take_state_to_save("w", "in").is_some());
}

#[test]
fn a_state_failure_is_warned_once_per_watch() {
    let mut reg = Registry::new();
    reg.bind("w", spec(&[("watch.in", "inbox")]), false, 0);
    assert!(reg.first_state_warning("w", "in"));
    assert!(!reg.first_state_warning("w", "in"));
}
