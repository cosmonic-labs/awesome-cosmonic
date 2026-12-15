//! Pure helpers for what the workload's `source` returns: turning a listing
//! into engine stats, and hashing a file that arrives in chunks.
//!
//! Nothing here touches a file system or the WIT bindings. The plugin has no
//! filesystem (desktop host plugins get no preopen); it calls the owning
//! workload's `source.list` and `source.read`, and feeds the results to these
//! functions. That also keeps them testable on the host.

use sha2::{Digest, Sha256};

use crate::engine::FileStat;

/// Most entries one listing returns, so a folder of millions of files cannot
/// exhaust the plugin's memory (which every workload shares).
pub const MAX_ENTRIES: usize = 10_000;

/// Bytes requested per `source.read`; the caller yields between reads.
pub const HASH_CHUNK: usize = 64 * 1024;

/// Prefix of every event id, so an id says what it is.
pub const ID_PREFIX: &str = "sha256:";

/// The diagnostic for a workload that has a `handler` export but no `source`
/// export. `watcher.register` returns it as `watch-error.other(..)`.
pub const NO_SOURCE: &str = "no source export";

/// One entry as the workload's `source.list` reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub name: String,
    pub size: u64,
    pub modified_ns: u64,
    pub is_dir: bool,
}

/// The length to pass to `source.read` for one chunk.
pub fn chunk_len() -> u32 {
    u32::try_from(HASH_CHUNK).unwrap_or(u32::MAX)
}

/// Keep the regular files of a listing, sorted by name. Folders and names that
/// are empty, contain `/` or `\` or control characters, or are `.` or `..`
/// are dropped (the workload is not trusted to return a name that cannot
/// leave the folder), as are repeated names. At most [`MAX_ENTRIES`] remain.
pub fn to_stats(entries: Vec<RawEntry>) -> Vec<FileStat> {
    let mut out: Vec<FileStat> = entries
        .into_iter()
        .filter(|e| !e.is_dir && valid_name(&e.name))
        .map(|e| FileStat {
            path: e.name,
            size: e.size,
            mtime: e.modified_ns,
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out.truncate(MAX_ENTRIES);
    out
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

/// A SHA-256 computation over one file, fed a chunk at a time so the plugin can
/// yield between reads instead of stalling every workload for the length of a
/// large file.
///
/// Loop: ask `source.read` for [`chunk_len`] bytes at [`HashJob::offset`], pass
/// them to [`HashJob::feed`], and stop when it returns an id. Per the `source`
/// contract a short read means end of file.
pub struct HashJob {
    hasher: Sha256,
    read: u64,
    expected: u64,
}

impl HashJob {
    /// `expected` is the size the listing reported; a different length at the
    /// end means the file changed under us.
    pub fn new(expected: u64) -> HashJob {
        HashJob {
            hasher: Sha256::new(),
            read: 0,
            expected,
        }
    }

    /// Where the next read starts.
    pub fn offset(&self) -> u64 {
        self.read
    }

    /// Hash one chunk. `Ok(None)` means read more; `Ok(Some(id))` is the
    /// finished event id (the chunk was short, so the file ended).
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Option<String>, String> {
        if chunk.len() > HASH_CHUNK {
            return Err("source returned more bytes than requested".to_string());
        }
        self.hasher.update(chunk);
        self.read += chunk.len() as u64;
        if self.read > self.expected {
            return Err("file changed while being hashed".to_string());
        }
        if chunk.len() < HASH_CHUNK {
            if self.read != self.expected {
                return Err("file changed while being hashed".to_string());
            }
            return Ok(Some(self.id()));
        }
        Ok(None)
    }

    fn id(&self) -> String {
        let digest = self.hasher.clone().finalize();
        let mut id = String::with_capacity(ID_PREFIX.len() + 64);
        id.push_str(ID_PREFIX);
        for byte in digest {
            id.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
            id.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap_or('0'));
        }
        id
    }
}

/// Hash bytes already in memory the way the plugin hashes a file read from a
/// source (tests and simple callers).
pub fn hash_bytes(data: &[u8], expected: u64) -> Result<String, String> {
    let mut job = HashJob::new(expected);
    loop {
        let start = usize::try_from(job.offset())
            .unwrap_or(usize::MAX)
            .min(data.len());
        let end = (start + HASH_CHUNK).min(data.len());
        if let Some(id) = job.feed(&data[start..end])? {
            return Ok(id);
        }
    }
}

#[cfg(test)]
#[path = "fsio_tests.rs"]
mod tests;
