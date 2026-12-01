//! Optional receiver for GitLab webhooks (Pipeline events and Job events).
//!
//! Polling alone is complete; webhooks only make it faster: a job event updates
//! the failed-job list directly, a pipeline event updates the status and wakes
//! the poller to fetch the details. Meant to sit behind nginx on localhost, so
//! it handles one small request per connection, one at a time.

use crate::state::{Info, Job};
use crate::{log, time, Shared};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

const MAX_HEAD: usize = 32 << 10;
/// Pipeline events list every job of the pipeline, so they can get large.
const MAX_BODY: usize = 64 << 20;

pub fn serve(shared: Arc<Shared>, listener: TcpListener, secret: String) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let (code, text) = match read_request(&mut stream, &secret) {
            Ok(body) => match apply(&shared, &body) {
                Some(_) => (200, "ok"),
                None => (400, "unrecognized payload"),
            },
            Err(e) => e,
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {code} {text}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}\n",
            text.len() + 1
        );
    }
}

/// Returns the body of an authenticated POST, or the error response to send.
fn read_request(stream: &mut TcpStream, secret: &str) -> Result<Vec<u8>, (u16, &'static str)> {
    let bad = (400, "bad request");
    let timeout = Some(Duration::from_secs(10));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(bad);
        }
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return Err(bad),
        }
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| bad)?;
    let mut lines = head.split("\r\n");
    if !lines.next().unwrap_or("").starts_with("POST ") {
        return Err((405, "method not allowed"));
    }
    let (mut token, mut length) = (None, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("x-gitlab-token") {
            token = Some(value);
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        }
    }
    // Compare without an early exit so timing does not leak the secret.
    let token = token.unwrap_or("").as_bytes();
    let diff = token.len() ^ secret.len()
        | token.iter().zip(secret.as_bytes()).fold(0, |d, (a, b)| d | (a ^ b) as usize);
    if diff != 0 {
        return Err((401, "unauthorized"));
    }
    let length = length.ok_or((411, "length required"))?;
    if length > MAX_BODY {
        return Err((413, "payload too large"));
    }
    let mut body = buf.split_off(head_end + 4);
    body.reserve(length.saturating_sub(body.len()));
    while body.len() < length {
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => body.extend_from_slice(&chunk[..n]),
            _ => return Err(bad),
        }
    }
    body.truncate(length);
    Ok(body)
}

/// Applies one event. `None` if the payload is not a GitLab event at all.
pub fn apply(shared: &Shared, body: &[u8]) -> Option<bool> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let kind = v["object_kind"].as_str()?;
    shared.hooks.fetch_add(1, Ordering::Relaxed);
    if let Some(project) = v["project"]["path_with_namespace"].as_str() {
        if project != shared.cfg.project {
            return Some(false);
        }
    }
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let changed = match kind {
        "pipeline" => {
            let a = &v["object_attributes"];
            let info = Info {
                id: a["id"].as_u64()?,
                ref_: text(&a["ref"]),
                sha: text(&a["sha"]),
                status: text(&a["status"]),
                source: text(&a["source"]),
                created: a["created_at"].as_str().and_then(time::parse).unwrap_or_else(time::now),
                updated: 0,
            };
            if info.status.is_empty() {
                return None;
            }
            let parent = v["source_pipeline"]["pipeline_id"].as_u64();
            shared.state.lock().unwrap().apply_pipeline_event(info, parent)
        }
        "build" => {
            let job = Job {
                id: v["build_id"].as_u64()?,
                name: text(&v["build_name"]),
                stage: text(&v["build_stage"]),
                allow_failure: v["build_allow_failure"].as_bool().unwrap_or(false),
                reason: text(&v["build_failure_reason"]),
            };
            let pipeline = v["pipeline_id"].as_u64()?;
            let status = v["build_status"].as_str()?;
            shared.state.lock().unwrap().apply_job_event(pipeline, job, status)
        }
        _ => false,
    };
    if changed {
        shared.wake.notify();
        shared.render.notify();
    }
    Some(changed)
}

pub fn bind(addr: &str) -> TcpListener {
    match TcpListener::bind(addr) {
        Ok(l) => {
            log(&format!("webhook receiver listening on {addr}"));
            l
        }
        Err(e) => {
            log(&format!("cannot listen on {addr}: {e}"));
            std::process::exit(1);
        }
    }
}
