//! Binding config parser: turns the host's `Vec<(String, String)>` config map
//! into a validated [`Spec`]. The schema is closed: any unknown key is an error
//! that names the key. Pure: no clock, no I/O.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const MIN_POLL_INTERVAL_MS: u64 = 100;
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 2_000;
pub const DEFAULT_SETTLE_MS: u64 = 2_000;
pub const DEFAULT_MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;
pub const DEFAULT_STARTUP_SCAN: bool = true;
pub const DEFAULT_MAX_REGISTRATIONS: u32 = 8;
pub const DEFAULT_RETRY_MAX_ATTEMPTS: u32 = 5;
pub const DEFAULT_RETRY_BACKOFF_MS: u64 = 1_000;
pub const MAX_WATCH_NAME_LEN: usize = 64;

/// A watch declared in the binding (`watch.<name>` plus `pattern.<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchDecl {
    pub name: String,
    /// Normalized, relative, `/`-separated; `.` means the granted folder itself.
    pub path: String,
    /// File-name globs; `["*"]` when no `pattern.<name>` key is given.
    pub patterns: Vec<String>,
}

/// The parsed binding config, with defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// Declared watches, sorted by name.
    pub watches: Vec<WatchDecl>,
    pub poll_interval_ms: u64,
    pub settle_ms: u64,
    pub max_file_size: u64,
    pub startup_scan: bool,
    pub max_registrations: u32,
    pub retry_max_attempts: u32,
    pub retry_backoff_ms: u64,
}

impl Default for Spec {
    fn default() -> Self {
        Spec {
            watches: Vec::new(),
            poll_interval_ms: DEFAULT_POLL_INTERVAL_MS,
            settle_ms: DEFAULT_SETTLE_MS,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            startup_scan: DEFAULT_STARTUP_SCAN,
            max_registrations: DEFAULT_MAX_REGISTRATIONS,
            retry_max_attempts: DEFAULT_RETRY_MAX_ATTEMPTS,
            retry_backoff_ms: DEFAULT_RETRY_BACKOFF_MS,
        }
    }
}

/// Why a binding config was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    /// A key outside the closed schema.
    UnknownKey(String),
    /// The same key appears twice.
    DuplicateKey(String),
    /// A known key with a bad value, or a bad cross-key reference.
    InvalidValue { key: String, reason: String },
}

/// Keep log and error text short and free of control characters.
fn clean(s: &str) -> String {
    s.chars()
        .take(64)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpecError::UnknownKey(k) => write!(f, "unknown binding key {:?}", clean(k)),
            SpecError::DuplicateKey(k) => write!(f, "duplicate binding key {:?}", clean(k)),
            SpecError::InvalidValue { key, reason } => {
                write!(
                    f,
                    "invalid value for binding key {:?}: {}",
                    clean(key),
                    reason
                )
            }
        }
    }
}

impl std::error::Error for SpecError {}

fn invalid(key: &str, reason: impl Into<String>) -> SpecError {
    SpecError::InvalidValue {
        key: key.to_string(),
        reason: reason.into(),
    }
}

impl Spec {
    /// Parse the binding config map. Unknown keys, duplicate keys and invalid
    /// values are errors; the first one found (in input order) is returned.
    pub fn from_config(config: &[(String, String)]) -> Result<Spec, SpecError> {
        let mut spec = Spec::default();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        let mut patterns: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (key, value) in config {
            if !seen.insert(key.as_str()) {
                return Err(SpecError::DuplicateKey(key.clone()));
            }
            if let Some(name) = key.strip_prefix("watch.") {
                validate_watch_name(name).map_err(|r| invalid(key, r))?;
                paths.insert(
                    name.to_string(),
                    normalize_watch_path(value).map_err(|r| invalid(key, r))?,
                );
                continue;
            }
            if let Some(name) = key.strip_prefix("pattern.") {
                validate_watch_name(name).map_err(|r| invalid(key, r))?;
                patterns.insert(
                    name.to_string(),
                    parse_patterns(value).map_err(|r| invalid(key, r))?,
                );
                continue;
            }
            match key.as_str() {
                "poll-interval" => {
                    let ms = parse_duration_ms(value).map_err(|r| invalid(key, r))?;
                    if ms < MIN_POLL_INTERVAL_MS {
                        return Err(invalid(
                            key,
                            format!("must be at least {MIN_POLL_INTERVAL_MS}ms"),
                        ));
                    }
                    spec.poll_interval_ms = ms;
                }
                "settle" => {
                    spec.settle_ms = parse_duration_ms(value).map_err(|r| invalid(key, r))?
                }
                "max-file-size" => {
                    let n = parse_size(value).map_err(|r| invalid(key, r))?;
                    if n == 0 {
                        return Err(invalid(key, "must be greater than zero"));
                    }
                    spec.max_file_size = n;
                }
                "startup-scan" => {
                    spec.startup_scan = parse_bool(value).map_err(|r| invalid(key, r))?
                }
                "max-registrations" => {
                    spec.max_registrations = parse_u32(value).map_err(|r| invalid(key, r))?
                }
                "retry.max-attempts" => {
                    let n = parse_u32(value).map_err(|r| invalid(key, r))?;
                    if n == 0 {
                        return Err(invalid(key, "must be at least 1"));
                    }
                    spec.retry_max_attempts = n;
                }
                "retry.backoff" => {
                    spec.retry_backoff_ms = parse_duration_ms(value).map_err(|r| invalid(key, r))?
                }
                _ => return Err(SpecError::UnknownKey(key.clone())),
            }
        }
        for name in patterns.keys() {
            if !paths.contains_key(name) {
                return Err(invalid(
                    &format!("pattern.{name}"),
                    format!("no matching watch.{name}"),
                ));
            }
        }
        spec.watches = paths
            .into_iter()
            .map(|(name, path)| {
                let pats = patterns.remove(&name).unwrap_or_else(default_patterns);
                WatchDecl {
                    name,
                    path,
                    patterns: pats,
                }
            })
            .collect();
        Ok(spec)
    }
}

/// The patterns used when a watch has no `pattern.<name>` key.
pub fn default_patterns() -> Vec<String> {
    vec!["*".to_string()]
}

/// A watch name is 1 to 64 ASCII letters, digits, `-`, `_` or `.`.
pub fn validate_watch_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_WATCH_NAME_LEN {
        return Err(format!(
            "watch name must be 1 to {MAX_WATCH_NAME_LEN} characters"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("watch name may only use ASCII letters, digits, '-', '_' and '.'".to_string());
    }
    Ok(())
}

/// Check a watch folder is relative with no `..`, and normalize it: drop empty
/// and `.` components and join with `/`. The granted folder itself is `.`.
pub fn normalize_watch_path(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("path is empty".to_string());
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err("path contains control characters".to_string());
    }
    if raw.contains('\\') {
        return Err("path must use '/' separators".to_string());
    }
    if raw.starts_with('/') || matches!(raw.as_bytes(), [a, b':', ..] if a.is_ascii_alphabetic()) {
        return Err("path must be relative to a granted folder".to_string());
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in raw.split('/') {
        match comp {
            "" | "." => {}
            ".." => return Err("path must not contain '..'".to_string()),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        Ok(".".to_string())
    } else {
        Ok(parts.join("/"))
    }
}

/// Parse `500ms`, `2s`, `1m` or `1h` into milliseconds. A unit is required.
pub fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    let (num, unit_ms) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1_000)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600_000)
    } else {
        return Err("duration needs a unit: ms, s, m or h (for example 500ms, 2s, 1m)".to_string());
    };
    let n = parse_digits(num)?;
    n.checked_mul(unit_ms)
        .ok_or_else(|| "duration is too large".to_string())
}

/// Parse `10MB`, `512KiB`, `100B` or a plain byte count. `KB`/`MB`/`GB` are
/// powers of 1000, `KiB`/`MiB`/`GiB` powers of 1024. Units ignore case.
pub fn parse_size(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    let idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(idx);
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => return Err("size unit must be B, KB, MB, GB, KiB, MiB or GiB".to_string()),
    };
    let n = parse_digits(num)?;
    n.checked_mul(mult)
        .ok_or_else(|| "size is too large".to_string())
}

fn parse_digits(num: &str) -> Result<u64, String> {
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected a whole number".to_string());
    }
    num.parse::<u64>()
        .map_err(|_| "number is too large".to_string())
}

fn parse_u32(raw: &str) -> Result<u32, String> {
    let n = parse_digits(raw.trim())?;
    u32::try_from(n).map_err(|_| "number is too large".to_string())
}

fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("expected true or false".to_string()),
    }
}

/// Split a comma-separated glob list, validating each entry and dropping
/// duplicates. Patterns match file names only, so `/` is rejected; only `*`
/// and `?` are special, and `[ ] { }` are rejected rather than ignored.
pub fn parse_patterns(raw: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let p = part.trim();
        validate_pattern(p)?;
        if !out.iter().any(|q| q == p) {
            out.push(p.to_string());
        }
    }
    Ok(out)
}

/// Validate one glob (see [`parse_patterns`]).
pub fn validate_pattern(p: &str) -> Result<(), String> {
    if p.is_empty() {
        return Err("empty pattern".to_string());
    }
    if p.chars().any(|c| c.is_control() || matches!(c, '/' | '\\')) {
        return Err("patterns match file names, not paths".to_string());
    }
    if p.chars().any(|c| matches!(c, '[' | ']' | '{' | '}')) {
        return Err("only '*' and '?' are supported in patterns".to_string());
    }
    Ok(())
}

/// Match a file name against a glob (`*` any run, `?` one char), ignoring ASCII case.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let n: Vec<char> = name.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some(&'*') => {
                star = Some((pi, ni));
                pi += 1;
            }
            Some(&c) if c == '?' || Some(&c) == n.get(ni) => {
                pi += 1;
                ni += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    pi = sp + 1;
                    ni = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    while p.get(pi) == Some(&'*') {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
#[path = "spec_tests.rs"]
mod tests;
