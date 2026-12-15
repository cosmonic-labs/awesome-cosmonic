//! The event log.
//!
//! A component instance lives for one call, so a `static` would not survive
//! from `on-file` to the next `GET /events`. Events are therefore kept in one
//! hidden file in the workload's own folder, `/inbox/.events`, one line per
//! delivery: `seq TAB name TAB size TAB id TAB attempt TAB received-ms`.
//! Names starting with `.` are never listed to the trigger and never accepted
//! from uploads, so the log is not itself delivered as a file.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

/// The workload's folder grant (see `deploy/workload.yaml`).
pub const DIR: &str = "/inbox";
const LOG: &str = "/inbox/.events";
const LOG_TMP: &str = "/inbox/.events.tmp";
/// Events served and kept after a compaction.
pub const CAP: usize = 100;
/// The log is cut back to `CAP` lines once it has this many.
const COMPACT_AT: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    pub name: String,
    pub size: u64,
    pub id: String,
    pub attempt: u32,
    pub received_ms: u64,
}

/// Replace control characters (tab and newline would break the log format).
pub fn clean(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

pub fn encode(e: &Event) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\n",
        e.seq,
        clean(&e.name),
        e.size,
        clean(&e.id),
        e.attempt,
        e.received_ms
    )
}

pub fn decode(line: &str) -> Option<Event> {
    let mut f = line.split('\t');
    let event = Event {
        seq: f.next()?.parse().ok()?,
        name: f.next()?.to_string(),
        size: f.next()?.parse().ok()?,
        id: f.next()?.to_string(),
        attempt: f.next()?.parse().ok()?,
        received_ms: f.next()?.trim_end().parse().ok()?,
    };
    f.next().is_none().then_some(event)
}

/// Every event in the log, oldest first; none if there is no log yet.
fn load_all() -> io::Result<Vec<Event>> {
    match fs::read_to_string(LOG) {
        Ok(text) => Ok(text.lines().filter_map(decode).collect()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

/// The last `CAP` events with `seq` greater than `after`, oldest first.
pub fn since(after: u64) -> io::Result<Vec<Event>> {
    let all = load_all()?;
    let start = all.len().saturating_sub(CAP);
    Ok(all
        .into_iter()
        .skip(start)
        .filter(|e| e.seq > after)
        .collect())
}

/// Record one delivery and return its sequence number.
pub fn append(name: &str, size: u64, id: &str, attempt: u32) -> io::Result<u64> {
    let mut all = load_all()?;
    let seq = all.last().map_or(1, |e| e.seq.saturating_add(1));
    let received_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    let event = Event {
        seq,
        name: name.to_string(),
        size,
        id: id.to_string(),
        attempt,
        received_ms,
    };
    // One `write_all` of one whole line, so two instances cannot interleave
    // inside a line.
    let mut file = OpenOptions::new().create(true).append(true).open(LOG)?;
    file.write_all(encode(&event).as_bytes())?;
    drop(file);
    all.push(event);
    if all.len() >= COMPACT_AT {
        let keep = all.len() - CAP;
        let text: String = all.iter().skip(keep).map(encode).collect();
        fs::write(LOG_TMP, text)?;
        fs::rename(LOG_TMP, LOG)?;
    }
    Ok(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let e = Event {
            seq: 3,
            name: "a b.pdf".into(),
            size: 10,
            id: "abc".into(),
            attempt: 1,
            received_ms: 5,
        };
        assert_eq!(decode(&encode(&e)), Some(e));
    }

    #[test]
    fn control_characters_cannot_break_a_line() {
        let e = Event {
            seq: 1,
            name: "a\tb\nc".into(),
            size: 1,
            id: "x".into(),
            attempt: 1,
            received_ms: 1,
        };
        let back = decode(&encode(&e));
        assert_eq!(back.map(|b| b.name), Some("a?b?c".to_string()));
    }

    #[test]
    fn garbage_is_skipped() {
        assert_eq!(decode("nonsense"), None);
        assert_eq!(decode("1\ta\t2\tid\t1\t5\textra"), None);
    }
}
