//! Binding configuration, and the rules for watch names, globs and paths.
//!
//! Pure: no clock, no filesystem, no bindings.

use std::collections::{BTreeMap, BTreeSet};

/// The deepest path a watch covers, counted in components.
pub const MAX_DEPTH: usize = 32;

/// The longest path, folder or relative, accepted anywhere.
pub const MAX_PATH_LEN: usize = 4096;

/// What `exclude.<name>` defaults to: hidden files and the usual temporary
/// names editors and downloaders write before renaming.
pub const DEFAULT_EXCLUDE: &str = ".*,*~,*.tmp,*.swp,*.part";

/// Whether files present when watching begins are delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Initial {
    /// Record them as already delivered.
    None,
    /// Deliver each as `created`.
    Existing,
}

/// The workload-wide settings of a binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub poll_interval_ms: u64,
    pub settle_ms: u64,
    pub initial: Initial,
    pub max_entries: usize,
    pub max_in_flight: usize,
    pub retry_max_attempts: u32,
    pub retry_backoff_ms: u64,
    /// How long a handler call may run before it is cancelled and retried.
    pub handler_timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            poll_interval_ms: 1_000,
            settle_ms: 1_000,
            initial: Initial::None,
            max_entries: 10_000,
            max_in_flight: 8,
            retry_max_attempts: 3,
            retry_backoff_ms: 1_000,
            handler_timeout_ms: 60_000,
        }
    }
}

/// A file-name glob: `*` matches any run of characters, `?` any one, and
/// everything else itself. Matching is case-sensitive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glob(Vec<char>);

impl Glob {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty() {
            return Err("a pattern cannot be empty".to_string());
        }
        if text.len() > 255 {
            return Err(format!("pattern '{text}' is longer than 255 bytes"));
        }
        if text.contains('/') {
            return Err(format!(
                "pattern '{text}' contains '/': patterns match file names, not paths"
            ));
        }
        if text.chars().any(char::is_control) {
            return Err("a pattern cannot contain control characters".to_string());
        }
        Ok(Self(text.chars().collect()))
    }

    pub fn matches(&self, name: &str) -> bool {
        let name: Vec<char> = name.chars().collect();
        let pattern = &self.0;
        let (mut p, mut n) = (0, 0);
        // Where the last `*` was, and the name position it is matching up to.
        let mut star: Option<(usize, usize)> = None;
        while n < name.len() {
            match pattern.get(p) {
                Some('*') => {
                    star = Some((p, n));
                    p += 1;
                }
                Some('?') => {
                    p += 1;
                    n += 1;
                }
                Some(c) if *c == name[n] => {
                    p += 1;
                    n += 1;
                }
                _ => match star {
                    // Let the last `*` take one more character and try again.
                    Some((star_p, star_n)) => {
                        star = Some((star_p, star_n + 1));
                        p = star_p + 1;
                        n = star_n + 1;
                    }
                    None => return false,
                },
            }
        }
        pattern[p..].iter().all(|c| *c == '*')
    }
}

impl std::fmt::Display for Glob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|c| write!(f, "{c}"))
    }
}

/// One declared watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchSpec {
    /// An absolute folder path in the plugin's own filesystem, normalized by
    /// [`normalize_folder`].
    pub folder: String,
    pub include: Vec<Glob>,
    pub exclude: Vec<Glob>,
    pub recursive: bool,
}

impl WatchSpec {
    fn excluded(&self, name: &str) -> bool {
        self.exclude.iter().any(|glob| glob.matches(name))
    }

    /// Whether a regular file named `name` gets events.
    pub fn covers_file(&self, name: &str) -> bool {
        self.include.iter().any(|glob| glob.matches(name)) && !self.excluded(name)
    }

    /// Whether a subfolder named `name` is looked into.
    pub fn enters_folder(&self, name: &str) -> bool {
        self.recursive && !self.excluded(name)
    }

    /// Check a path a workload passed to `reader` against this watch: well
    /// formed, and one the watch would deliver events for.
    pub fn check_path(&self, path: &str) -> Result<(), String> {
        if path.is_empty() {
            return Err("the path is empty".to_string());
        }
        if path.len() > MAX_PATH_LEN {
            return Err(format!("the path is longer than {MAX_PATH_LEN} bytes"));
        }
        if path.starts_with('/') {
            return Err("the path is absolute; paths are relative to the watch".to_string());
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts.iter().any(|part| part.is_empty()) {
            return Err("the path has an empty component".to_string());
        }
        if parts.iter().any(|part| *part == "." || *part == "..") {
            return Err("the path has a '.' or '..' component".to_string());
        }
        if parts.len() > MAX_DEPTH {
            return Err(format!("the path is deeper than {MAX_DEPTH} components"));
        }
        let (name, folders) = parts.split_last().expect("split gives at least one part");
        if !folders.is_empty() && !self.recursive {
            return Err("the path is in a subfolder, and the watch is not recursive".to_string());
        }
        if folders.iter().any(|folder| !self.enters_folder(folder)) {
            return Err("the path is in a folder the watch excludes".to_string());
        }
        if !self.covers_file(name) {
            return Err("the watch's patterns do not cover this file name".to_string());
        }
        Ok(())
    }
}

/// A parsed binding: the workload's watches and settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Binding {
    pub watches: BTreeMap<String, WatchSpec>,
    pub limits: Limits,
}

/// Check a watch name: 1 to 64 ASCII letters, digits, `-`, `_` or `.`.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err(format!(
            "watch name '{name}' must be 1 to 64 characters long"
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "watch name '{name}' may only use ASCII letters, digits, '-', '_' and '.'"
        ));
    }
    Ok(())
}

/// Normalize an absolute folder path: no trailing `/` (except for `/` itself),
/// and no empty, `.` or `..` components.
pub fn normalize_folder(path: &str) -> Result<String, String> {
    if path.len() > MAX_PATH_LEN {
        return Err(format!("folder is longer than {MAX_PATH_LEN} bytes"));
    }
    let Some(rest) = path.strip_prefix('/') else {
        return Err(format!(
            "folder '{path}' is not absolute: name a folder inside one of the plugin's \
             volume mounts, such as /inbox"
        ));
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() {
        return Ok("/".to_string());
    }
    for part in rest.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!(
                "folder '{path}' has an empty, '.' or '..' component"
            ));
        }
        if part.chars().any(char::is_control) {
            return Err("a folder cannot contain control characters".to_string());
        }
    }
    Ok(format!("/{rest}"))
}

/// Find the mount a folder lies in: the index of the longest mount path that
/// equals or contains `folder`, and the folder's path relative to it (empty
/// for the mount itself). Mounts that do not normalize are skipped.
pub fn resolve_mount<S: AsRef<str>>(mounts: &[S], folder: &str) -> Option<(usize, String)> {
    let mut best: Option<(usize, usize, String)> = None;
    for (index, mount) in mounts.iter().enumerate() {
        let Ok(mount) = normalize_folder(mount.as_ref()) else {
            continue;
        };
        let sub = if folder == mount {
            Some(String::new())
        } else if mount == "/" {
            Some(folder[1..].to_string())
        } else {
            folder
                .strip_prefix(&mount)
                .and_then(|rest| rest.strip_prefix('/'))
                .map(str::to_string)
        };
        if let Some(sub) = sub
            && best.as_ref().is_none_or(|(_, len, _)| mount.len() > *len)
        {
            best = Some((index, mount.len(), sub));
        }
    }
    best.map(|(index, _, sub)| (index, sub))
}

/// Parse a duration such as `500ms`, `2s`, `1m` or `1h`, into milliseconds.
/// Units may be combined, as in `1m30s`.
pub fn parse_duration_ms(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("a duration cannot be empty".to_string());
    }
    let mut total: u64 = 0;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            return Err(format!("'{text}': expected a number before '{rest}'"));
        }
        let number: u64 = rest[..digits]
            .parse()
            .map_err(|_| format!("'{text}': '{}' is too large", &rest[..digits]))?;
        rest = &rest[digits..];
        let unit_len = rest.len()
            - rest
                .trim_start_matches(|c: char| c.is_ascii_alphabetic())
                .len();
        let scale = match &rest[..unit_len] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "" => return Err(format!("'{text}': {number} needs a unit (ms, s, m or h)")),
            other => {
                return Err(format!(
                    "'{text}': unknown unit '{other}' (use ms, s, m or h)"
                ));
            }
        };
        rest = &rest[unit_len..];
        total = number
            .checked_mul(scale)
            .and_then(|part| total.checked_add(part))
            .ok_or_else(|| format!("'{text}' is too long"))?;
    }
    Ok(total)
}

/// Format milliseconds in the largest unit that divides them exactly.
pub fn format_ms(ms: u64) -> String {
    for (scale, unit) in [(3_600_000, "h"), (60_000, "m"), (1_000, "s")] {
        if ms >= scale && ms.is_multiple_of(scale) {
            return format!("{}{unit}", ms / scale);
        }
    }
    format!("{ms}ms")
}

fn parse_globs(key: &str, value: &str, allow_empty: bool) -> Result<Vec<Glob>, String> {
    let globs = value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(Glob::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("{key}: {err}"))?;
    if globs.is_empty() && !allow_empty {
        return Err(format!("{key}: an empty list would match nothing"));
    }
    Ok(globs)
}

fn parse_in_range<T: std::str::FromStr + PartialOrd + std::fmt::Display>(
    key: &str,
    value: &str,
    min: T,
    max: T,
) -> Result<T, String> {
    let parsed: T = value
        .trim()
        .parse()
        .map_err(|_| format!("{key}: '{value}' is not a whole number"))?;
    if parsed < min || parsed > max {
        return Err(format!("{key}: {parsed} is not between {min} and {max}"));
    }
    Ok(parsed)
}

fn duration_in_range(key: &str, value: &str, min: u64, max: u64) -> Result<u64, String> {
    let ms = parse_duration_ms(value).map_err(|err| format!("{key}: {err}"))?;
    if ms < min || ms > max {
        return Err(format!(
            "{key}: {} is not between {} and {}",
            format_ms(ms),
            format_ms(min),
            format_ms(max)
        ));
    }
    Ok(ms)
}

#[derive(Default)]
struct WatchKeys {
    folder: Option<String>,
    include: Option<Vec<Glob>>,
    exclude: Option<Vec<Glob>>,
    recursive: Option<bool>,
}

impl Binding {
    /// Parse the `config` of every `cosmonic:file-trigger` entry bound to one
    /// workload. Each key may appear once across all entries; unknown keys and
    /// invalid values are errors.
    pub fn parse_entries<'a, E>(entries: impl IntoIterator<Item = E>) -> Result<Self, String>
    where
        E: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut seen = BTreeSet::new();
        let mut watches: BTreeMap<String, WatchKeys> = BTreeMap::new();
        let mut limits = Limits::default();
        for entry in entries {
            for (key, value) in entry {
                if !seen.insert(key.to_string()) {
                    return Err(format!("{key} is set more than once"));
                }
                match key {
                    "poll-interval" => {
                        limits.poll_interval_ms = duration_in_range(key, value, 100, 3_600_000)?;
                    }
                    "settle" => limits.settle_ms = duration_in_range(key, value, 0, 3_600_000)?,
                    "initial" => {
                        limits.initial = match value.trim() {
                            "none" => Initial::None,
                            "existing" => Initial::Existing,
                            other => {
                                return Err(format!(
                                    "{key}: '{other}' is neither 'none' nor 'existing'"
                                ));
                            }
                        };
                    }
                    "max-entries" => limits.max_entries = parse_in_range(key, value, 1, 100_000)?,
                    "max-in-flight" => limits.max_in_flight = parse_in_range(key, value, 1, 64)?,
                    "retry.max-attempts" => {
                        limits.retry_max_attempts = parse_in_range(key, value, 1, 10)?;
                    }
                    "handler-timeout" => {
                        limits.handler_timeout_ms = duration_in_range(key, value, 100, 3_600_000)?;
                    }
                    "retry.backoff" => {
                        limits.retry_backoff_ms = duration_in_range(key, value, 10, 3_600_000)?;
                    }
                    _ => {
                        let Some((kind, name)) = key.split_once('.') else {
                            return Err(format!("unknown key '{key}'"));
                        };
                        if !matches!(kind, "watch" | "include" | "exclude" | "recursive") {
                            return Err(format!("unknown key '{key}'"));
                        }
                        validate_name(name).map_err(|err| format!("{key}: {err}"))?;
                        let watch = watches.entry(name.to_string()).or_default();
                        match kind {
                            "watch" => {
                                watch.folder = Some(
                                    normalize_folder(value.trim())
                                        .map_err(|err| format!("{key}: {err}"))?,
                                );
                            }
                            "include" => watch.include = Some(parse_globs(key, value, false)?),
                            "exclude" => watch.exclude = Some(parse_globs(key, value, true)?),
                            _ => {
                                watch.recursive = Some(match value.trim() {
                                    "true" => true,
                                    "false" => false,
                                    other => {
                                        return Err(format!(
                                            "{key}: '{other}' is neither 'true' nor 'false'"
                                        ));
                                    }
                                });
                            }
                        }
                    }
                }
            }
        }
        let watches = watches
            .into_iter()
            .map(|(name, keys)| {
                let folder = keys.folder.ok_or_else(|| {
                    format!("watch '{name}' has settings but no 'watch.{name}' folder")
                })?;
                let exclude = match keys.exclude {
                    Some(exclude) => exclude,
                    None => parse_globs("exclude", DEFAULT_EXCLUDE, true)?,
                };
                Ok((
                    name,
                    WatchSpec {
                        folder,
                        include: keys.include.unwrap_or_else(|| {
                            vec![Glob::parse("*").expect("'*' is a valid pattern")]
                        }),
                        exclude,
                        recursive: keys.recursive.unwrap_or(false),
                    },
                ))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self { watches, limits })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(text: &str) -> Glob {
        Glob::parse(text).unwrap()
    }

    fn parse(pairs: &[(&'static str, &'static str)]) -> Result<Binding, String> {
        Binding::parse_entries([pairs.iter().copied()])
    }

    #[test]
    fn globs_match_like_shell_file_names() {
        assert!(glob("*").matches("anything.txt"));
        assert!(glob("*").matches(""));
        assert!(glob("*.csv").matches("orders.csv"));
        assert!(!glob("*.csv").matches("orders.csv.tmp"));
        assert!(!glob("*.csv").matches("orders.CSV"));
        assert!(glob("report-??.pdf").matches("report-07.pdf"));
        assert!(!glob("report-??.pdf").matches("report-7.pdf"));
        assert!(glob("a*b*c").matches("aXXbYYc"));
        assert!(glob("a*b*c").matches("abc"));
        assert!(!glob("a*b*c").matches("aXXbYY"));
        assert!(glob("*a*").matches("banana"));
        assert!(glob(".*").matches(".hidden"));
        assert!(!glob(".*").matches("visible"));
        assert!(glob("*~").matches("notes.txt~"));
        assert!(glob("naïve-?").matches("naïve-é"));
    }

    #[test]
    fn globs_refuse_paths_and_empties() {
        assert!(Glob::parse("").is_err());
        assert!(Glob::parse("a/b").is_err());
        assert!(Glob::parse("a\nb").is_err());
        assert!(Glob::parse(&"x".repeat(256)).is_err());
    }

    #[test]
    fn names_follow_the_wit_rule() {
        assert!(validate_name("orders").is_ok());
        assert!(validate_name("a.b-c_d9").is_ok());
        assert!(validate_name(&"x".repeat(64)).is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name(&"x".repeat(65)).is_err());
        assert!(validate_name("has space").is_err());
        assert!(validate_name("slash/").is_err());
    }

    #[test]
    fn folders_normalize() {
        assert_eq!(normalize_folder("/inbox").unwrap(), "/inbox");
        assert_eq!(normalize_folder("/inbox/").unwrap(), "/inbox");
        assert_eq!(normalize_folder("/inbox/orders").unwrap(), "/inbox/orders");
        assert_eq!(normalize_folder("/").unwrap(), "/");
        assert!(normalize_folder("inbox").is_err());
        assert!(normalize_folder("").is_err());
        assert!(normalize_folder("/inbox//orders").is_err());
        assert!(normalize_folder("/inbox/../etc").is_err());
        assert!(normalize_folder("/inbox/./orders").is_err());
    }

    #[test]
    fn folders_resolve_to_the_deepest_mount() {
        let mounts = ["/inbox", "/inbox/deep", "/data/"];
        assert_eq!(resolve_mount(&mounts, "/inbox"), Some((0, String::new())));
        assert_eq!(
            resolve_mount(&mounts, "/inbox/orders"),
            Some((0, "orders".to_string()))
        );
        assert_eq!(
            resolve_mount(&mounts, "/inbox/deep/x/y"),
            Some((1, "x/y".to_string()))
        );
        assert_eq!(
            resolve_mount(&mounts, "/data/a"),
            Some((2, "a".to_string()))
        );
        // A shared prefix is not containment.
        assert_eq!(resolve_mount(&mounts, "/inboxes"), None);
        assert_eq!(resolve_mount(&mounts, "/elsewhere"), None);
        assert_eq!(resolve_mount(&["/"], "/a/b"), Some((0, "a/b".to_string())));
        assert_eq!(resolve_mount::<&str>(&[], "/a"), None);
    }

    #[test]
    fn durations_parse_and_format() {
        assert_eq!(parse_duration_ms("500ms").unwrap(), 500);
        assert_eq!(parse_duration_ms("2s").unwrap(), 2_000);
        assert_eq!(parse_duration_ms("1m30s").unwrap(), 90_000);
        assert_eq!(parse_duration_ms("1h").unwrap(), 3_600_000);
        assert_eq!(parse_duration_ms("0s").unwrap(), 0);
        assert!(parse_duration_ms("").is_err());
        assert!(parse_duration_ms("5").is_err());
        assert!(parse_duration_ms("5d").is_err());
        assert!(parse_duration_ms("s").is_err());
        assert!(parse_duration_ms("99999999999999999999s").is_err());
        assert_eq!(format_ms(500), "500ms");
        assert_eq!(format_ms(2_000), "2s");
        assert_eq!(format_ms(90_000), "90s");
        assert_eq!(format_ms(120_000), "2m");
        assert_eq!(format_ms(3_600_000), "1h");
        assert_eq!(format_ms(0), "0ms");
    }

    #[test]
    fn an_empty_binding_has_defaults_and_no_watches() {
        let binding = parse(&[]).unwrap();
        assert!(binding.watches.is_empty());
        assert_eq!(binding.limits, Limits::default());
    }

    #[test]
    fn watches_parse_with_defaults() {
        let binding = parse(&[("watch.orders", "/inbox/orders/")]).unwrap();
        let watch = &binding.watches["orders"];
        assert_eq!(watch.folder, "/inbox/orders");
        assert!(!watch.recursive);
        assert!(watch.covers_file("a.csv"));
        assert!(!watch.covers_file(".hidden"));
        assert!(!watch.covers_file("draft.tmp"));
        assert!(!watch.covers_file("notes~"));
        assert!(!watch.covers_file("upload.part"));
        assert!(!watch.covers_file(".x.swp"));
    }

    #[test]
    fn watch_keys_parse() {
        let binding = parse(&[
            ("watch.a", "/data"),
            ("include.a", "*.csv, *.json"),
            ("exclude.a", ""),
            ("recursive.a", "true"),
        ])
        .unwrap();
        let watch = &binding.watches["a"];
        assert!(watch.recursive);
        assert!(watch.covers_file("x.csv"));
        assert!(watch.covers_file(".hidden.json"));
        assert!(!watch.covers_file("x.txt"));
        assert!(watch.enters_folder(".git"));
    }

    #[test]
    fn workload_keys_parse() {
        let binding = parse(&[
            ("poll-interval", "250ms"),
            ("settle", "0s"),
            ("initial", "existing"),
            ("max-entries", "50"),
            ("max-in-flight", "2"),
            ("retry.max-attempts", "5"),
            ("retry.backoff", "100ms"),
            ("handler-timeout", "30s"),
        ])
        .unwrap();
        assert_eq!(
            binding.limits,
            Limits {
                poll_interval_ms: 250,
                settle_ms: 0,
                initial: Initial::Existing,
                max_entries: 50,
                max_in_flight: 2,
                retry_max_attempts: 5,
                retry_backoff_ms: 100,
                handler_timeout_ms: 30_000,
            }
        );
    }

    #[test]
    fn bad_bindings_are_refused() {
        let refused = |pairs: &[(&'static str, &'static str)], needle: &str| {
            let err = parse(pairs).unwrap_err();
            assert!(err.contains(needle), "expected '{needle}' in: {err}");
        };
        refused(&[("colour", "blue")], "unknown key");
        refused(&[("watch", "/x")], "unknown key");
        refused(&[("folder.a", "/x")], "unknown key");
        refused(&[("watch.bad name", "/x")], "may only use");
        refused(&[("watch.a", "relative")], "not absolute");
        refused(&[("watch.a", "/a/../b")], "'..'");
        refused(&[("include.a", "*.csv")], "no 'watch.a' folder");
        refused(&[("watch.a", "/x"), ("include.a", "")], "match nothing");
        refused(&[("watch.a", "/x"), ("include.a", "a/b")], "file names");
        refused(&[("watch.a", "/x"), ("recursive.a", "yes")], "neither");
        refused(&[("poll-interval", "50ms")], "between 100ms and 1h");
        refused(&[("poll-interval", "2")], "needs a unit");
        refused(&[("settle", "2h")], "between");
        refused(&[("initial", "all")], "neither");
        refused(&[("max-entries", "0")], "between 1 and 100000");
        refused(&[("max-entries", "many")], "whole number");
        refused(&[("max-in-flight", "65")], "between 1 and 64");
        refused(&[("retry.max-attempts", "0")], "between 1 and 10");
        refused(&[("retry.backoff", "1ms")], "between 10ms and 1h");
        refused(&[("handler-timeout", "50ms")], "between 100ms and 1h");
    }

    #[test]
    fn a_key_set_in_two_entries_is_refused() {
        let first = [("watch.a", "/x")];
        let second = [("watch.a", "/y")];
        let err =
            Binding::parse_entries([first.iter().copied(), second.iter().copied()]).unwrap_err();
        assert!(err.contains("more than once"), "{err}");

        let first = [("watch.a", "/x"), ("settle", "1s")];
        let second = [("watch.b", "/y"), ("include.a", "*.csv")];
        let binding =
            Binding::parse_entries([first.iter().copied(), second.iter().copied()]).unwrap();
        assert_eq!(binding.watches.len(), 2);
        assert!(!binding.watches["a"].covers_file("x.txt"));
    }

    #[test]
    fn reader_paths_are_checked_against_the_watch() {
        let flat = parse(&[("watch.a", "/x"), ("include.a", "*.csv")])
            .unwrap()
            .watches
            .remove("a")
            .unwrap();
        assert!(flat.check_path("orders.csv").is_ok());
        let refused = |watch: &WatchSpec, path: &str, needle: &str| {
            let err = watch.check_path(path).unwrap_err();
            assert!(
                err.contains(needle),
                "'{path}': expected '{needle}' in: {err}"
            );
        };
        refused(&flat, "", "empty");
        refused(&flat, "/etc/passwd", "absolute");
        refused(&flat, "../x.csv", "'..'");
        refused(&flat, "./x.csv", "'.'");
        refused(&flat, "a//x.csv", "empty component");
        refused(&flat, "a/x.csv", "not recursive");
        refused(&flat, "orders.txt", "do not cover");
        refused(&flat, ".orders.csv", "do not cover");

        let deep = parse(&[("watch.a", "/x"), ("recursive.a", "true")])
            .unwrap()
            .watches
            .remove("a")
            .unwrap();
        assert!(deep.check_path("a/b/c.txt").is_ok());
        refused(&deep, ".git/config", "excludes");
        refused(&deep, &vec!["d"; MAX_DEPTH + 1].join("/"), "deeper");
        assert!(deep.check_path(&vec!["d"; MAX_DEPTH].join("/")).is_ok());
    }
}
