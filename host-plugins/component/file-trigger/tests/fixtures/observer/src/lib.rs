//! Test workload for the file-trigger plugin.
//!
//! Exports `handler` and logs every event to stderr for the end-to-end test:
//!
//! - `observer: change watch=W path=P kind=K size=N id=I attempt=A`, then, for
//!   a created or modified file, `observer: read watch=W path=P bytes=N
//!   text=T` with the file read back through `reader`
//! - `observer: resync watch=W reason=R id=I attempt=A`
//!
//! The file name selects handler behavior:
//!
//! - `retry-*` answers `retry` until the third attempt
//! - `fail-*`  answers `failed`
//! - `slow-*`  takes 2 seconds
//! - `hang-*`  takes 8 seconds, longer than the binding's `handler-timeout`
//! - anything else answers `ok`
//!
//! It also serves `reader` over HTTP, so tests can call it directly:
//!
//! - `GET /list?watch=W`          a line per file, `path<TAB>size`, then
//!   `complete=true|false`
//! - `GET /stat?watch=W&path=P`   `size=N`
//! - `GET /read?watch=W&path=P&offset=N`   the file's bytes from `N`, or 0
//!
//! A refused call answers 4xx or 5xx with the error case, such as
//! `invalid-path: ...`.

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "observer", generate_all });
}

use bindings::cosmonic::file_trigger::reader;
use bindings::cosmonic::file_trigger::types::{
    Change, FileEvent, ReadError, ResyncEvent, ResyncReason,
};
use bindings::exports::cosmonic::file_trigger::handler::{Guest as HandlerGuest, HandlerError};
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::clocks::monotonic_clock;
use bindings::wasi::http::types::{ErrorCode, Fields, Method, Request, Response};

/// Write one log line in a single write, so lines from handlers running
/// concurrently do not interleave.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let line = format!("{}\n", format_args!($($arg)*));
        let _ = std::io::stderr().write_all(line.as_bytes());
    }};
}

struct Observer;

/// Read a file through `reader`, from `offset` to its end.
async fn read_all(watch: &str, path: &str, offset: u64) -> Result<Vec<u8>, ReadError> {
    let (bytes, done) = reader::read(watch.to_string(), path.to_string(), offset).await?;
    let out = bytes.collect().await;
    // The stream ending alone does not mean every byte arrived.
    done.await?;
    Ok(out)
}

/// Text safe for one log line.
fn printable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .take(64)
        .map(|c| {
            if c.is_whitespace() || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect()
}

impl HandlerGuest for Observer {
    async fn on_change(event: FileEvent) -> Result<(), HandlerError> {
        let (kind, size) = match &event.change {
            Change::Created(info) => ("created", Some(info.size)),
            Change::Modified(info) => ("modified", Some(info.size)),
            Change::Deleted => ("deleted", None),
        };
        say!(
            "observer: change watch={} path={} kind={kind} size={} id={} attempt={}",
            event.watch,
            event.path,
            size.map_or("none".to_string(), |s| s.to_string()),
            event.id,
            event.attempt,
        );
        if size.is_some() {
            match read_all(&event.watch, &event.path, 0).await {
                Ok(bytes) => say!(
                    "observer: read watch={} path={} bytes={} text={}",
                    event.watch,
                    event.path,
                    bytes.len(),
                    printable(&bytes)
                ),
                Err(err) => say!(
                    "observer: read watch={} path={} error={}",
                    event.watch,
                    event.path,
                    describe(&err)
                ),
            }
        }
        let name = event.path.rsplit('/').next().unwrap_or_default();
        match name.split('-').next() {
            Some("retry") if event.attempt < 3 => Err(HandlerError::Retry(Some(format!(
                "attempt {} of 3",
                event.attempt
            )))),
            Some("fail") => Err(HandlerError::Failed(Some("this file always fails".into()))),
            Some("hang") => {
                monotonic_clock::wait_for(8_000_000_000).await;
                say!("observer: finished path={}", event.path);
                Ok(())
            }
            Some("slow") => {
                monotonic_clock::wait_for(2_000_000_000).await;
                say!("observer: finished path={}", event.path);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn on_resync(event: ResyncEvent) -> Result<(), HandlerError> {
        let reason = match event.reason {
            ResyncReason::Started => "started",
            ResyncReason::Overflow => "overflow",
            ResyncReason::Other(_) => "other",
        };
        say!(
            "observer: resync watch={} reason={reason} id={} attempt={}",
            event.watch,
            event.id,
            event.attempt
        );
        Ok(())
    }
}

impl HttpGuest for Observer {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let target = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let watch = param(query, "watch").unwrap_or_default();
        let file = param(query, "path").unwrap_or_default();
        let offset = param(query, "offset")
            .and_then(|offset| offset.parse().ok())
            .unwrap_or(0);
        let result: Result<Vec<u8>, ReadError> = match (request.get_method(), path) {
            (Method::Get, "/list") => reader::list(watch).await.map(|listing| {
                let mut body: String = listing
                    .entries
                    .into_iter()
                    .map(|entry| format!("{}\t{}\n", entry.path, entry.info.size))
                    .collect();
                body.push_str(&format!("complete={}\n", listing.complete));
                body.into_bytes()
            }),
            (Method::Get, "/stat") => reader::stat(watch, file)
                .await
                .map(|info| format!("size={}\n", info.size).into_bytes()),
            (Method::Get, "/read") => read_all(&watch, &file, offset).await,
            _ => return Ok(respond(404, b"not found\n".to_vec())),
        };
        Ok(match result {
            Ok(body) => respond(200, body),
            Err(err) => respond(
                status_of(&err),
                format!("{}\n", describe(&err)).into_bytes(),
            ),
        })
    }
}

fn describe(err: &ReadError) -> String {
    match err {
        ReadError::AccessDenied => "access-denied".to_string(),
        ReadError::UnknownWatch => "unknown-watch".to_string(),
        ReadError::InvalidPath(detail) => format!("invalid-path: {detail}"),
        ReadError::NotFound => "not-found".to_string(),
        ReadError::Other(detail) => format!("other: {}", detail.clone().unwrap_or_default()),
    }
}

fn status_of(err: &ReadError) -> u16 {
    match err {
        ReadError::AccessDenied => 403,
        ReadError::NotFound | ReadError::UnknownWatch => 404,
        ReadError::InvalidPath(_) => 400,
        ReadError::Other(_) => 500,
    }
}

/// One query parameter, percent-decoded.
fn param(query: &str, name: &str) -> Option<String> {
    let raw = query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value)
    })?;
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        match byte {
            b'+' => bytes.push(b' '),
            b'%' if rest.len() >= 2 => {
                let hex = std::str::from_utf8(&rest[..2]).ok()?;
                bytes.push(u8::from_str_radix(hex, 16).ok()?);
                rest = &rest[2..];
            }
            other => bytes.push(other),
        }
    }
    String::from_utf8(bytes).ok()
}

fn respond(status: u16, body: Vec<u8>) -> Response {
    let headers = Fields::new();
    let _ = headers.set("content-type", &[b"text/plain; charset=utf-8".to_vec()]);
    let (mut tx, rx) = bindings::wit_stream::new();
    let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _sent) = Response::new(headers, Some(rx), trailers_rx);
    let _ = response.set_status_code(status);
    response
}

bindings::export!(Observer with_types_in bindings);
