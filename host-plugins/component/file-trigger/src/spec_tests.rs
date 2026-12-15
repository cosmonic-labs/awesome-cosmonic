use super::*;

fn cfg(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn empty_config_gives_documented_defaults() {
    let s = Spec::from_config(&[]).expect("empty config is valid");
    assert_eq!(s, Spec::default());
    assert_eq!(s.poll_interval_ms, 2_000);
    assert_eq!(s.settle_ms, 2_000);
    assert_eq!(s.max_file_size, 64 * 1024 * 1024);
    assert!(s.startup_scan);
    assert_eq!(s.max_registrations, 8);
    assert_eq!(s.retry_max_attempts, 5);
    assert_eq!(s.retry_backoff_ms, 1_000);
    assert!(s.watches.is_empty());
}

#[test]
fn full_config_parses() {
    let s = Spec::from_config(&cfg(&[
        ("watch.inbox", "incoming/scans"),
        ("pattern.inbox", "*.pdf, *.jpg"),
        ("watch.all", "./other/"),
        ("poll-interval", "500ms"),
        ("settle", "3s"),
        ("max-file-size", "10MB"),
        ("startup-scan", "false"),
        ("max-registrations", "2"),
        ("retry.max-attempts", "3"),
        ("retry.backoff", "1m"),
    ]))
    .expect("valid config");
    assert_eq!(s.poll_interval_ms, 500);
    assert_eq!(s.settle_ms, 3_000);
    assert_eq!(s.max_file_size, 10_000_000);
    assert!(!s.startup_scan);
    assert_eq!(s.max_registrations, 2);
    assert_eq!(s.retry_max_attempts, 3);
    assert_eq!(s.retry_backoff_ms, 60_000);
    assert_eq!(s.watches.len(), 2);
    assert_eq!(s.watches[0].name, "all");
    assert_eq!(s.watches[0].path, "other");
    assert_eq!(s.watches[0].patterns, vec!["*".to_string()]);
    assert_eq!(s.watches[1].name, "inbox");
    assert_eq!(s.watches[1].path, "incoming/scans");
    assert_eq!(
        s.watches[1].patterns,
        vec!["*.pdf".to_string(), "*.jpg".to_string()]
    );
}

#[test]
fn unknown_key_is_an_error_naming_the_key() {
    let err = Spec::from_config(&cfg(&[("settle", "1s"), ("pol-interval", "1s")])).unwrap_err();
    assert_eq!(err, SpecError::UnknownKey("pol-interval".to_string()));
    assert!(err.to_string().contains("pol-interval"));
    // Prefixes are part of the schema only with a dot and a name.
    assert!(matches!(
        Spec::from_config(&cfg(&[("watch", "x")])),
        Err(SpecError::UnknownKey(_))
    ));
    assert!(matches!(
        Spec::from_config(&cfg(&[("retry.limit", "1")])),
        Err(SpecError::UnknownKey(_))
    ));
}

#[test]
fn duplicate_key_is_an_error() {
    let err = Spec::from_config(&cfg(&[("settle", "1s"), ("settle", "2s")])).unwrap_err();
    assert_eq!(err, SpecError::DuplicateKey("settle".to_string()));
}

#[test]
fn watch_paths_must_be_relative_without_dotdot() {
    for bad in ["/etc", "../x", "a/../b", "a/..", "C:/x", "a\\b", "", "  "] {
        let r = Spec::from_config(&cfg(&[("watch.w", bad)]));
        assert!(
            matches!(r, Err(SpecError::InvalidValue { .. })),
            "{bad:?} should be rejected"
        );
    }
    assert_eq!(normalize_watch_path("a//b/./c/"), Ok("a/b/c".to_string()));
    assert_eq!(normalize_watch_path("."), Ok(".".to_string()));
    assert_eq!(normalize_watch_path("./"), Ok(".".to_string()));
    assert_eq!(normalize_watch_path("..hidden"), Ok("..hidden".to_string()));
}

#[test]
fn durations_and_sizes() {
    assert_eq!(parse_duration_ms("500ms"), Ok(500));
    assert_eq!(parse_duration_ms("2s"), Ok(2_000));
    assert_eq!(parse_duration_ms("1m"), Ok(60_000));
    assert_eq!(parse_duration_ms("1h"), Ok(3_600_000));
    for bad in [
        "",
        "5",
        "s",
        "1.5s",
        "-1s",
        "+1s",
        "1 d",
        "1x",
        "99999999999999999999s",
    ] {
        assert!(parse_duration_ms(bad).is_err(), "{bad:?}");
    }
    assert_eq!(parse_size("10MB"), Ok(10_000_000));
    assert_eq!(parse_size("512KiB"), Ok(524_288));
    assert_eq!(parse_size("1GiB"), Ok(1 << 30));
    assert_eq!(parse_size("100"), Ok(100));
    assert_eq!(parse_size("7B"), Ok(7));
    for bad in ["", "MB", "1TB", "1.5MB", "-1MB"] {
        assert!(parse_size(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn invalid_values_are_rejected_with_the_key() {
    let cases: [(&str, &str); 8] = [
        ("poll-interval", "50ms"),
        ("poll-interval", "fast"),
        ("settle", "2"),
        ("max-file-size", "0"),
        ("startup-scan", "yes"),
        ("max-registrations", "-1"),
        ("retry.max-attempts", "0"),
        ("retry.backoff", "later"),
    ];
    for (k, v) in cases {
        match Spec::from_config(&cfg(&[(k, v)])) {
            Err(SpecError::InvalidValue { key, .. }) => assert_eq!(key, k),
            other => panic!("{k}={v} gave {other:?}"),
        }
    }
}

#[test]
fn pattern_needs_a_matching_watch_and_valid_globs() {
    let r = Spec::from_config(&cfg(&[("pattern.x", "*.pdf")]));
    assert!(matches!(r, Err(SpecError::InvalidValue { ref key, .. }) if key == "pattern.x"));
    for bad in ["", "*.pdf,", "a/b", "[ab]", "{a,b}"] {
        let r = Spec::from_config(&cfg(&[("watch.x", "d"), ("pattern.x", bad)]));
        assert!(r.is_err(), "{bad:?}");
    }
    let s =
        Spec::from_config(&cfg(&[("watch.x", "d"), ("pattern.x", "*.pdf,*.pdf")])).expect("valid");
    assert_eq!(s.watches[0].patterns, vec!["*.pdf".to_string()]);
}

#[test]
fn bad_watch_names_are_rejected() {
    for bad in ["watch.", "watch.a b", "watch.a/b"] {
        assert!(Spec::from_config(&cfg(&[(bad, "d")])).is_err(), "{bad:?}");
    }
    let long = format!("watch.{}", "a".repeat(65));
    assert!(Spec::from_config(&cfg(&[(long.as_str(), "d")])).is_err());
}

#[test]
fn glob_matching() {
    assert!(glob_match("*.pdf", "a.pdf"));
    assert!(glob_match("*.pdf", "A.PDF"));
    assert!(glob_match("*", ""));
    assert!(glob_match("*", "anything.bin"));
    assert!(glob_match("scan-??.jpg", "scan-01.jpg"));
    assert!(!glob_match("scan-??.jpg", "scan-1.jpg"));
    assert!(!glob_match("*.pdf", "a.pdf.part"));
    assert!(glob_match("*.p*f", "x.pdf"));
    assert!(glob_match("a*b*c", "aXXbYYc"));
    assert!(!glob_match("a*b*c", "aXXbYY"));
    assert!(!glob_match("", "a"));
    assert!(glob_match("", ""));
}
