//! HTTP helpers for the WASI 0.3 `wasi:http/handler` export.

use std::fs::{self, File};
use std::io::Write;

use serde_json::Value;
use wit_bindgen::StreamResult;

use crate::bindings::wasi::http::types::{Fields, Request, Response};
use crate::store::DIR;

/// Uploads above this size are refused.
pub const MAX_UPLOAD: u64 = 20 * 1024 * 1024;

pub enum SaveError {
    TooLarge,
    Io(String),
}

pub fn respond(status: u16, content_type: &str, body: Vec<u8>) -> Response {
    let headers = Fields::new();
    let _ = headers.set("content-type", &[content_type.as_bytes().to_vec()]);
    let _ = headers.set("cache-control", &[b"no-store".to_vec()]);
    let (mut tx, rx) = crate::bindings::wit_stream::new();
    let (trailers_tx, trailers_rx) = crate::bindings::wit_future::new(|| Ok(None));
    wit_bindgen::spawn_local(async move {
        tx.write_all(body).await;
        drop(tx);
        let _ = trailers_tx.write(Ok(None)).await;
    });
    let (response, _sent) = Response::new(headers, Some(rx), trailers_rx);
    let _ = response.set_status_code(status);
    response
}

pub fn json(status: u16, value: &Value) -> Response {
    respond(status, "application/json", value.to_string().into_bytes())
}

/// Stream the request body into `/inbox/<name>`, at most `MAX_UPLOAD` bytes.
///
/// The bytes go to a hidden `.upload-<name>` file first and are renamed when
/// complete, so the trigger never lists a half-written upload.
pub async fn save_body(request: Request, name: &str) -> Result<u64, SaveError> {
    let tmp = format!("{DIR}/.upload-{name}");
    let dest = format!("{DIR}/{name}");
    let mut file = File::create(&tmp).map_err(|e| SaveError::Io(format!("{:?}", e.kind())))?;

    let (tx, rx) = crate::bindings::wit_future::new(|| Ok(()));
    let (mut stream, trailers) = Request::consume_body(request, rx);
    drop(tx);

    let mut total: u64 = 0;
    let mut failure = None;
    loop {
        let (status, chunk) = stream.read(Vec::with_capacity(64 * 1024)).await;
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_UPLOAD {
            failure = Some(SaveError::TooLarge);
            break;
        }
        if let Err(err) = file.write_all(&chunk) {
            failure = Some(SaveError::Io(format!("{:?}", err.kind())));
            break;
        }
        if !matches!(status, StreamResult::Complete(_)) {
            break;
        }
    }
    if failure.is_none() {
        let _ = trailers.await;
    }
    drop(file);

    if let Some(err) = failure {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(SaveError::Io(format!("{:?}", err.kind())));
    }
    Ok(total)
}

pub fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b, hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
