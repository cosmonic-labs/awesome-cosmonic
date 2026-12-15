//! End-to-end tests against an already-deployed `drop-notify`.
//!
//! Ignored by default. Deploy the example first (see
//! `examples/drop-notify/README.md`), then run:
//!
//! ```text
//! DROP_INBOX=/absolute/host/inbox/folder \
//!   cargo test --test e2e -- --ignored --test-threads=1
//! ```
//!
//! The app is reached at `http://127.0.0.1:8200` with the header
//! `Host: drop-notify.localhost`. `DROP_INBOX` is the host folder mounted as the
//! workload's `/inbox`. No dependencies: a plain HTTP/1.1 request over
//! `TcpStream`. Times compare the test's wall clock with the `received_ms` the
//! workload recorded, so both must run on the same machine.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ADDR: &str = "127.0.0.1:8200";
const HOST: &str = "drop-notify.localhost";
/// The deployed `settle` (see `deploy/workload.yaml`).
const SETTLE_MS: u64 = 2_000;
/// Allowed difference between the two clocks' readings.
const SLACK_MS: u64 = 100;
const WAIT: Duration = Duration::from_secs(15);
/// Long enough for a second poll (2 s) to have shown a duplicate.
const QUIET: Duration = Duration::from_secs(5);

/// A minimal valid one-page PDF.
fn tiny_pdf(tag: &str) -> Vec<u8> {
    let mut pdf = String::new();
    let mut offsets = Vec::new();
    pdf.push_str("%PDF-1.4\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_string(),
    ];
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
    }
    // The tag makes the content, and so the hash, unique to one run.
    pdf.push_str(&format!("% {tag}\n"));
    let xref = pdf.len();
    pdf.push_str("xref\n0 4\n0000000000 65535 f \n");
    for off in offsets {
        pdf.push_str(&format!("{off:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    ));
    pdf.into_bytes()
}

fn now_ms() -> u64 {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970");
    u64::try_from(d.as_millis()).expect("fits u64")
}

fn inbox() -> PathBuf {
    let dir =
        std::env::var("DROP_INBOX").expect("set DROP_INBOX to the host folder mounted at /inbox");
    PathBuf::from(dir)
}

/// A name no earlier run used, so old events never match.
fn unique(prefix: &str) -> String {
    format!("{prefix}-{}-{}.pdf", std::process::id(), now_ms())
}

// ---- HTTP -----------------------------------------------------------------

/// Decode a `Transfer-Encoding: chunked` body.
fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(eol) = body.windows(2).position(|w| w == b"\r\n") {
        let size_text = String::from_utf8_lossy(&body[..eol]);
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        body = &body[eol + 2..];
        if size == 0 || body.len() < size {
            if size != 0 {
                out.extend_from_slice(body);
            }
            break;
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
    out
}

/// `GET path`, returning the status code and the body.
fn get(path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(ADDR).expect("connect to drop-notify at 127.0.0.1:8200");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set timeout");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("send request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response to EOF");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response has headers");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = &raw[split + 4..];
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status line has a code");
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = if chunked {
        dechunk(body)
    } else {
        body.to_vec()
    };
    (status, String::from_utf8_lossy(&body).to_string())
}

// ---- events ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Event {
    seq: u64,
    name: String,
    size: u64,
    received_ms: u64,
}

/// The raw text after `"key":` in one flat JSON object.
fn field<'a>(object: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("\"{key}\":");
    let start = object.find(&marker)? + marker.len();
    Some(object[start..].trim_start())
}

fn number(object: &str, key: &str) -> Option<u64> {
    let text = field(object, key)?;
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

fn string(object: &str, key: &str) -> Option<String> {
    let text = field(object, key)?.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            c => out.push(c),
        }
    }
    None
}

/// Parse the `{"events":[{...},...]}` body. Event objects are flat.
fn parse_events(body: &str) -> Vec<Event> {
    let Some(start) = body.find('[') else {
        return Vec::new();
    };
    body[start..]
        .split('{')
        .skip(1)
        .filter_map(|object| {
            Some(Event {
                seq: number(object, "seq")?,
                name: string(object, "name")?,
                size: number(object, "size")?,
                received_ms: number(object, "received_ms")?,
            })
        })
        .collect()
}

fn events_after(after: u64) -> Vec<Event> {
    let (status, body) = get(&format!("/events?after={after}"));
    assert_eq!(status, 200, "GET /events: {body}");
    parse_events(&body)
}

fn last_seq() -> u64 {
    events_after(0).iter().map(|e| e.seq).max().unwrap_or(0)
}

/// Wait up to [`WAIT`] for an event named `name` after `after`, then watch for
/// [`QUIET`] to see no second one. Returns the single event.
fn expect_one_event(name: &str, after: u64) -> Event {
    let started = Instant::now();
    let first = loop {
        if let Some(e) = events_after(after).into_iter().find(|e| e.name == name) {
            break e;
        }
        assert!(
            started.elapsed() < WAIT,
            "no event for {name} within {WAIT:?}"
        );
        sleep(Duration::from_millis(500));
    };
    sleep(QUIET);
    let all: Vec<Event> = events_after(after)
        .into_iter()
        .filter(|e| e.name == name)
        .collect();
    assert_eq!(
        all,
        vec![first.clone()],
        "expected exactly one event for {name}"
    );
    first
}

// ---- tests ----------------------------------------------------------------

#[test]
#[ignore = "needs a deployed drop-notify and DROP_INBOX"]
fn a_new_pdf_is_delivered_once_after_the_settle() {
    let name = unique("e2e-new");
    let after = last_seq();
    let bytes = tiny_pdf(&name);
    fs::write(inbox().join(&name), &bytes).expect("write into the inbox");
    let written_ms = now_ms();

    let event = expect_one_event(&name, after);
    let _ = fs::remove_file(inbox().join(&name));

    assert_eq!(event.size, bytes.len() as u64);
    assert!(
        event.received_ms + SLACK_MS >= written_ms + SETTLE_MS,
        "delivered {} ms after the write, before the {SETTLE_MS} ms settle",
        event.received_ms.saturating_sub(written_ms)
    );
    assert!(
        event.received_ms <= written_ms + WAIT.as_millis() as u64,
        "delivered too late"
    );
}

#[test]
#[ignore = "needs a deployed drop-notify and DROP_INBOX"]
fn a_slow_writer_is_delivered_once_with_its_final_size() {
    let name = unique("e2e-slow");
    let after = last_seq();
    let path = inbox().join(&name);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("create file");
    let mut written = 0u64;
    for i in 0..5 {
        let line = format!("part {i} of {name}\n");
        file.write_all(line.as_bytes()).expect("append");
        file.sync_all().expect("sync");
        written += line.len() as u64;
        sleep(Duration::from_secs(1));
    }
    drop(file);
    let last_write_ms = now_ms();
    assert_eq!(fs::metadata(&path).expect("stat").len(), written);

    let event = expect_one_event(&name, after);
    let _ = fs::remove_file(&path);

    assert_eq!(event.size, written, "the event carries the final size");
    assert!(
        event.received_ms + SLACK_MS + 1_000 >= last_write_ms + SETTLE_MS,
        "delivered before the writer had settled"
    );
}

// ---- helpers' own tests (run by default) ----------------------------------

#[test]
fn parses_events_in_any_key_order() {
    let body = r#"{"events":[{"attempt":1,"id":"sha256:x","name":"a b.pdf","received_ms":1700000000123,"seq":7,"size":42},{"seq":8,"name":"q\"r.pdf","size":1,"received_ms":5}]}"#;
    let events = parse_events(body);
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0],
        Event {
            seq: 7,
            name: "a b.pdf".into(),
            size: 42,
            received_ms: 1_700_000_000_123
        }
    );
    assert_eq!(events[1].name, "q\"r.pdf");
    assert!(parse_events(r#"{"events":[]}"#).is_empty());
}

#[test]
fn decodes_chunked_bodies() {
    assert_eq!(
        dechunk(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"),
        b"hello world"
    );
    assert_eq!(dechunk(b"0\r\n\r\n"), b"");
}

#[test]
fn the_test_pdf_looks_like_a_pdf() {
    let pdf = tiny_pdf("x");
    assert!(pdf.starts_with(b"%PDF-1.4"));
    assert!(pdf.ends_with(b"%%EOF\n"));
}
