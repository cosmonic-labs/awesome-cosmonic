//! drop-notify: the basic file-trigger example.
//!
//! One component, three exports:
//!
//! - `cosmonic:watch/source` lets the file trigger list and read `/inbox`.
//! - `cosmonic:watch/handler` records each file the trigger delivers.
//! - `wasi:http/handler` serves the page (`GET /`), takes uploads
//!   (`POST /upload?name=`), deletes files (`POST /delete?name=`) and lists
//!   events (`GET /events?after=`).

// Generated bindings use `unsafe` for the canonical ABI; allowed only here.
#[allow(unsafe_code)]
mod bindings {
    wit_bindgen::generate!({
        // Fully qualified: two WIT folders are passed, so more than one package
        // is in play.
        world: "cosmonic-plugins:drop-notify/drop-notify",
        path: ["../../wit", "wit"],
        generate_all
    });
}

mod http;
mod inbox;
mod store;

use serde_json::json;

use bindings::cosmonic::watch::types::FileEvent;
use bindings::exports::cosmonic::watch::handler::{Guest as HandlerGuest, HandlerError};
use bindings::exports::cosmonic::watch::source::{Entry, Guest as SourceGuest, SourceError};
use bindings::exports::wasi::http::handler::Guest as HttpGuest;
use bindings::wasi::http::types::{ErrorCode, Method, Request, Response};
use inbox::Fail;

const PAGE: &str = include_str!("page.html");

struct App;

impl HandlerGuest for App {
    async fn on_file(event: FileEvent) -> Result<(), HandlerError> {
        let name = event.path.rsplit('/').next().unwrap_or(&event.path);
        eprintln!(
            "drop-notify: file {name} size={} id={} attempt={}",
            event.size, event.id, event.attempt
        );
        store::append(name, event.size, &event.id, event.attempt)
            .map(|_| ())
            // Not recorded: ask for another delivery rather than lose it.
            .map_err(|err| HandlerError::Retry(format!("cannot record event: {:?}", err.kind())))
    }
}

fn source_error(fail: Fail) -> SourceError {
    match fail {
        Fail::NotFound => SourceError::NotFound,
        Fail::Denied => SourceError::AccessDenied,
        Fail::Other(text) => SourceError::Other(text),
    }
}

impl SourceGuest for App {
    async fn list(watch: String, dir: String) -> Result<Vec<Entry>, SourceError> {
        let items = inbox::list(&watch, &dir).map_err(source_error)?;
        Ok(items
            .into_iter()
            .map(|i| Entry {
                name: i.name,
                size: i.size,
                modified_ns: i.modified_ns,
                is_dir: i.is_dir,
            })
            .collect())
    }

    async fn read(
        watch: String,
        path: String,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>, SourceError> {
        inbox::read(&watch, &path, offset, len).map_err(source_error)
    }

    async fn load_state(watch: String) -> Result<Option<Vec<u8>>, SourceError> {
        inbox::load_state(&watch).map_err(source_error)
    }

    async fn save_state(watch: String, state: Vec<u8>) -> Result<(), SourceError> {
        inbox::save_state(&watch, &state).map_err(source_error)
    }
}

impl HttpGuest for App {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let target = request.get_path_with_query().unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        let (path, query) = (path.to_string(), query.to_string());
        let name = http::query_param(&query, "name").unwrap_or_default();
        Ok(match (request.get_method(), path.as_str()) {
            (Method::Get, "/") => {
                http::respond(200, "text/html; charset=utf-8", PAGE.as_bytes().to_vec())
            }
            (Method::Get, "/events") => events(&query),
            (Method::Post, "/upload") => upload(request, &name).await,
            (Method::Post, "/delete") => delete(&name),
            _ => http::json(404, &json!({"error": "not found"})),
        })
    }
}

fn events(query: &str) -> Response {
    let after = http::query_param(query, "after")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    match store::since(after) {
        Ok(list) => {
            let events: Vec<_> = list
                .iter()
                .map(|e| {
                    json!({
                        "seq": e.seq, "name": e.name, "size": e.size, "id": e.id,
                        "attempt": e.attempt, "received_ms": e.received_ms,
                    })
                })
                .collect();
            http::json(200, &json!({ "events": events }))
        }
        Err(err) => http::json(
            500,
            &json!({"error": format!("cannot read events: {:?}", err.kind())}),
        ),
    }
}

async fn upload(request: Request, name: &str) -> Response {
    if !inbox::valid_name(name) {
        return http::json(
            400,
            &json!({"error": "invalid name: no '/', '..' or leading '.'"}),
        );
    }
    match http::save_body(request, name).await {
        Ok(size) => http::json(201, &json!({"name": name, "size": size})),
        Err(http::SaveError::TooLarge) => http::json(413, &json!({"error": "larger than 20 MB"})),
        Err(http::SaveError::Io(kind)) => {
            http::json(500, &json!({"error": format!("cannot save: {kind}")}))
        }
    }
}

fn delete(name: &str) -> Response {
    if !inbox::valid_name(name) {
        return http::json(400, &json!({"error": "invalid name"}));
    }
    match inbox::delete(name) {
        Ok(()) => http::json(200, &json!({"deleted": name})),
        Err(Fail::NotFound) => http::json(404, &json!({"error": "no such file"})),
        Err(_) => http::json(500, &json!({"error": "cannot delete"})),
    }
}

bindings::export!(App with_types_in bindings);
