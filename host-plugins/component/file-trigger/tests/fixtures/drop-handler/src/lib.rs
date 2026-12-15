//! Test workload for the file-trigger plugin.
//!
//! Export `handler` for file events and serve what arrived over HTTP:
//!
//! - `GET /events`  one line per delivery, `id<TAB>path<TAB>attempt`, oldest first.
//!
//! A component instance lives for one call, so events are appended to a log
//! file on a writable volume (`/state/events.log`, see `deploy/workload.yaml`)
//! and every one is also printed to stderr as `drop-handler: event ...`.
//!
//! The file name selects handler behavior, for the end-to-end test:
//!
//! - `retry-*` answers `retry` until the third attempt
//! - `exhaust-*` always answers `retry`
//! - `fail-*` answers `failed`
//! - anything else answers `ok`

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({
        world: "cosmonic-plugins:drop-handler/drop-handler",
        path: ["../../../wit", "wit"],
        generate_all
    });
}

use std::fs::OpenOptions;
use std::io::Write;

use bindings::cosmonic::watch::types::FileEvent;
use bindings::exports::cosmonic::watch::handler::{Guest as HandlerGuest, HandlerError};
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::http::types::{ErrorCode, Fields, Method, Request, Response};

/// Where events are recorded; the deployment mounts a writable volume here.
const LOG: &str = "/state/events.log";

struct DropHandler;

fn record(event: &FileEvent) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(LOG)?;
    // One `write_all` of one whole line, so concurrent instances do not
    // interleave inside a line.
    let line = format!("{}\t{}\t{}\n", event.id, event.path, event.attempt);
    file.write_all(line.as_bytes())
}

impl HandlerGuest for DropHandler {
    async fn on_file(event: FileEvent) -> Result<(), HandlerError> {
        eprintln!(
            "drop-handler: event id={} watch={} path={} size={} attempt={} missed={}",
            event.id, event.watch, event.path, event.size, event.attempt, event.missed
        );
        if let Err(err) = record(&event) {
            // Not recorded, so ask for another delivery rather than lose it.
            return Err(HandlerError::Retry(format!("cannot write {LOG}: {err}")));
        }
        let name = event.path.rsplit('/').next().unwrap_or(&event.path);
        match name.split('-').next() {
            Some("retry") if event.attempt < 3 => Err(HandlerError::Retry(format!(
                "attempt {} of 3",
                event.attempt
            ))),
            Some("exhaust") => Err(HandlerError::Retry("always retry".to_string())),
            Some("fail") => Err(HandlerError::Failed("this file always fails".to_string())),
            _ => Ok(()),
        }
    }
}

impl HttpGuest for DropHandler {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let target = request
            .get_path_with_query()
            .unwrap_or_else(|| "/".to_string());
        let path = target.split('?').next().unwrap_or("/");
        Ok(match (request.get_method(), path) {
            (Method::Get, "/events") => match std::fs::read_to_string(LOG) {
                Ok(text) => respond(200, text),
                // Nothing delivered yet.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    respond(200, String::new())
                }
                Err(err) => respond(500, format!("cannot read {LOG}: {err}\n")),
            },
            _ => respond(404, "not found\n".to_string()),
        })
    }
}

fn respond(status: u16, body: String) -> Response {
    let headers = Fields::new();
    let _ = headers.set("content-type", &[b"text/plain; charset=utf-8".to_vec()]);
    let (mut tx, rx) = bindings::wit_stream::new();
    let (trailers_tx, trailers_rx) = bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body.into_bytes()).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _sent) = Response::new(headers, Some(rx), trailers_rx);
    let _ = response.set_status_code(status);
    response
}

bindings::export!(DropHandler with_types_in bindings);
