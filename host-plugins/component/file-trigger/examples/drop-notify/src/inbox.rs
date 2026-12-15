//! The workload's own folder, `/inbox`: name rules, and what the trigger's
//! `source` export serves from it.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::UNIX_EPOCH;

use crate::store::DIR;

/// The only watch this workload serves (see `deploy/workload.yaml`).
pub const WATCH: &str = "inbox";

/// A file name this example accepts from the page: one plain name, no path.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.chars().any(char::is_control)
}

/// A name the trigger may see: hidden (dot) files such as the event log are not.
fn visible(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.')
}

/// Why a `source` call failed, before it is mapped to the WIT `source-error`.
pub enum Fail {
    NotFound,
    Denied,
    Other(String),
}

fn io_fail(err: io::Error) -> Fail {
    match err.kind() {
        io::ErrorKind::NotFound => Fail::NotFound,
        io::ErrorKind::PermissionDenied => Fail::Denied,
        // The kind only: an error's text could carry a host path.
        kind => Fail::Other(format!("{kind:?}")),
    }
}

/// `/inbox/<rel>` for a path relative to the grant; `.` is the grant itself.
fn resolve(watch: &str, rel: &str) -> Result<String, Fail> {
    if watch != WATCH {
        return Err(Fail::Denied);
    }
    if rel.starts_with('/') || rel.contains('\\') || rel.split('/').any(|part| part == "..") {
        return Err(Fail::Denied);
    }
    let rel = rel.trim_end_matches('/');
    Ok(if rel.is_empty() || rel == "." {
        DIR.to_string()
    } else {
        format!("{DIR}/{rel}")
    })
}

pub struct Item {
    pub name: String,
    pub size: u64,
    pub modified_ns: u64,
    pub is_dir: bool,
}

pub fn list(watch: &str, dir: &str) -> Result<Vec<Item>, Fail> {
    let mut items = Vec::new();
    for entry in fs::read_dir(resolve(watch, dir)?).map_err(io_fail)? {
        let entry = entry.map_err(io_fail)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !visible(&name) {
            continue;
        }
        // A file removed between the listing and here is simply skipped.
        let Ok(meta) = entry.metadata() else { continue };
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        items.push(Item {
            name,
            size: meta.len(),
            modified_ns,
            is_dir: meta.is_dir(),
        });
    }
    Ok(items)
}

pub fn read(watch: &str, path: &str, offset: u64, len: u32) -> Result<Vec<u8>, Fail> {
    let full = resolve(watch, path)?;
    if !path.rsplit('/').next().is_some_and(visible) {
        return Err(Fail::NotFound);
    }
    let mut file = fs::File::open(full).map_err(io_fail)?;
    file.seek(SeekFrom::Start(offset)).map_err(io_fail)?;
    // `take` + `read_to_end` loops until `len` bytes or end of file, so a short
    // result always means the file ended.
    let mut buf = Vec::new();
    file.take(u64::from(len))
        .read_to_end(&mut buf)
        .map_err(io_fail)?;
    Ok(buf)
}

/// Remove `/inbox/<name>`; the name must already satisfy `valid_name`.
pub fn delete(name: &str) -> Result<(), Fail> {
    fs::remove_file(format!("{DIR}/{name}")).map_err(io_fail)
}

/// The largest state the trigger may save or load (see `wit/source.wit`).
const MAX_STATE: usize = 1024 * 1024;

/// Where the trigger's state for `watch` lives: a dot-file in the folder, so
/// `list` never shows it and the trigger never delivers it.
fn state_path(watch: &str) -> Result<String, Fail> {
    // The watch name is only ever `WATCH`; anything else is refused, so the
    // name cannot carry a path.
    resolve(watch, &format!(".watch-state-{watch}"))
}

/// The state kept for `watch`, or `None` if there is none yet.
pub fn load_state(watch: &str) -> Result<Option<Vec<u8>>, Fail> {
    match fs::read(state_path(watch)?) {
        Ok(bytes) if bytes.len() <= MAX_STATE => Ok(Some(bytes)),
        Ok(_) => Err(Fail::Other("state file too large".to_string())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_fail(err)),
    }
}

/// Keep `state` for `watch`: write a temporary file, then rename it over the
/// old one, so a crash leaves either the old state or the new, never half.
pub fn save_state(watch: &str, state: &[u8]) -> Result<(), Fail> {
    if state.len() > MAX_STATE {
        return Err(Fail::Other("state larger than 1 MiB".to_string()));
    }
    let path = state_path(watch)?;
    let tmp = format!("{path}.tmp");
    fs::write(&tmp, state).map_err(io_fail)?;
    fs::rename(&tmp, &path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        io_fail(err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("report.pdf"));
        assert!(valid_name("my file (1).txt"));
        for bad in [
            "",
            ".hidden",
            "a/b",
            "..",
            "a..b",
            "a\\b",
            "x\ny",
            "/etc/passwd",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(!valid_name(&"a".repeat(201)));
    }

    #[test]
    fn state_lives_in_a_hidden_file_of_the_grant() {
        assert!(matches!(state_path("inbox"), Ok(p) if p == "/inbox/.watch-state-inbox"));
        assert!(state_path("other").is_err());
        assert!(!visible(".watch-state-inbox"));
    }

    #[test]
    fn resolve_stays_inside() {
        assert!(matches!(resolve("inbox", "."), Ok(p) if p == "/inbox"));
        assert!(matches!(resolve("inbox", "sub/x"), Ok(p) if p == "/inbox/sub/x"));
        assert!(resolve("inbox", "../x").is_err());
        assert!(resolve("inbox", "/x").is_err());
        assert!(resolve("other", ".").is_err());
    }
}
