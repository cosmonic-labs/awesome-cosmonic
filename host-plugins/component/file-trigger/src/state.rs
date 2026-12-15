//! Encoding of the handled-hash record the plugin keeps in the workload
//! through `source.save-state` and reads back with `source.load-state`.
//!
//! Format: UTF-8 text, one `sha256:<64 hex digits>` id per line, newest last.
//! At most [`MAX_HASHES`] ids are kept, so the record stays well under the
//! 1 MiB the `source` interface allows (10,000 lines of 72 bytes is 720 KB).
//! Pure: no clock, no bindings.

use crate::fsio::ID_PREFIX;

/// Most ids one record holds. The newest are kept.
pub const MAX_HASHES: usize = 10_000;

/// Largest record, in bytes, the `source` interface allows.
pub const MAX_STATE_BYTES: usize = 1024 * 1024;

/// Whether `line` is exactly one event id: the prefix and 64 lowercase hex
/// digits.
fn is_id(line: &str) -> bool {
    line.strip_prefix(ID_PREFIX).is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Encode `hashes` (oldest first) as a record. Entries that are not ids are
/// left out, and only the newest [`MAX_HASHES`] remain.
pub fn encode(hashes: &[String]) -> Vec<u8> {
    let valid: Vec<&String> = hashes.iter().filter(|h| is_id(h)).collect();
    let skip = valid.len().saturating_sub(MAX_HASHES);
    let mut out = String::new();
    for hash in &valid[skip..] {
        out.push_str(hash);
        out.push('\n');
    }
    out.into_bytes()
}

/// Decode a record into ids, oldest first. Lines that are not ids are skipped
/// (a damaged or foreign record yields fewer ids, never an error), a record
/// over [`MAX_STATE_BYTES`] or not UTF-8 yields none, and only the newest
/// [`MAX_HASHES`] are returned.
pub fn decode(bytes: &[u8]) -> Vec<String> {
    if bytes.len() > MAX_STATE_BYTES {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut out: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| is_id(line))
        .map(str::to_string)
        .collect();
    let skip = out.len().saturating_sub(MAX_HASHES);
    out.drain(..skip);
    out
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
