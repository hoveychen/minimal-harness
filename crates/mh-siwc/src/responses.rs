//! Codex subscription model catalog and Responses API streaming
//! (`https://chatgpt.com/backend-api/codex`).

use crate::error::{Error, Result};
use crate::json::Json;
use mh_auth::transport::{Request, Transport};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
pub const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";

pub fn models_url(base_url: &str) -> String {
    format!("{}/models", base_url.trim_end_matches('/'))
}

pub fn responses_url(base_url: &str) -> String {
    format!("{}/responses", base_url.trim_end_matches('/'))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub slug: String,
    pub display_name: String,
}

/// Parse model catalog from either `models[]` (Codex backend) or `data[]` (OpenAI-style).
/// If an entry carries `visibility`, only `"list"` entries are kept; server order is preserved.
pub fn parse_models(j: &Json) -> Result<Vec<Model>> {
    let arr = j
        .get("models")
        .or_else(|| j.get("data"))
        .and_then(|m| m.as_arr())
        .ok_or_else(|| Error::new("invalid_model_catalog", "missing models or data array"))?;
    let ok = |s: &&str| !s.is_empty() && s.len() <= 200;
    Ok(arr
        .iter()
        .filter(|m| match m.str("visibility") {
            Some(v) => v == "list",
            None => true,
        })
        .filter_map(|m| {
            let slug = m.str("slug").or_else(|| m.str("id")).filter(ok)?;
            let display_name = m
                .str("display_name")
                .or_else(|| m.str("name"))
                .filter(ok)
                .unwrap_or(slug);
            Some(Model { slug: slug.to_string(), display_name: display_name.to_string() })
        })
        .collect())
}

fn auth_headers(access_token: &str, account_id: Option<&str>, accept: &str, json_body: bool) -> Vec<(String, String)> {
    let mut headers = Vec::with_capacity(4);
    headers.push(("Authorization".into(), format!("Bearer {}", access_token)));
    if let Some(aid) = account_id.filter(|s| !s.is_empty()) {
        headers.push(("ChatGPT-Account-Id".into(), aid.to_string()));
    }
    if json_body {
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    headers.push(("Accept".into(), accept.into()));
    headers
}

pub fn list_models(
    t: &dyn Transport,
    base_url: &str,
    access_token: &str,
    account_id: Option<&str>,
) -> Result<Vec<Model>> {
    let resp = t
        .send(Request {
            method: "GET",
            url: models_url(base_url),
            headers: auth_headers(access_token, account_id, "application/json", false),
            body: vec![],
        })
        .map_err(Error::net)?;
    let (status, raw) = resp.read_text(4 << 20)?;
    let j = Json::parse(&raw).unwrap_or(Json::Null);
    if status != 200 {
        return Err(api_error(status, &j, &raw));
    }
    parse_models(&j)
}

/// Error from a non-2xx API response: structured `{"error":{code,message,param}}` or `{"detail": "..."}`.
pub fn api_error(status: u16, j: &Json, raw: &str) -> Error {
    let e = j.get("error");
    let code = e
        .and_then(|e| e.str("code").or_else(|| e.as_str()))
        .map(String::from)
        .unwrap_or_else(|| format!("http_{}", status));
    let msg = e
        .and_then(|e| e.str("message"))
        .or_else(|| j.str("detail"))
        .map(String::from)
        .unwrap_or_else(|| raw.chars().take(300).collect());
    Error {
        code,
        message: msg,
        status: Some(status),
        param: e.and_then(|e| e.str("param")).map(String::from),
        permanent: false,
    }
}

fn stream_error(obj: Option<&Json>, fallback: &str) -> Error {
    let code = obj.and_then(|o| o.str("code")).unwrap_or(fallback);
    let msg = obj.and_then(|o| o.str("message")).unwrap_or("response failed");
    let mut e = Error::new(code, msg);
    e.param = obj.and_then(|o| o.str("param")).map(String::from);
    e
}

/// Build a Responses request body with caller fields and mandatory `store:false, stream:true`.
pub fn request_body(model: &str, input: Json, instructions: Option<&str>, extra: Vec<(String, Json)>) -> Json {
    let mut b = Json::obj().with("model", model).with("input", input);
    if let Some(i) = instructions {
        b.set("instructions", i);
    }
    for (k, v) in extra {
        if !matches!(k.as_str(), "model" | "input" | "instructions" | "store" | "stream") {
            b.set(&k, v);
        }
    }
    b.set("store", false);
    b.set("stream", true);
    b
}

// ---------------------------------------------------------------- SSE

#[derive(Debug, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental `text/event-stream` parser (WHATWG event-stream rules: `event`/`data` fields,
/// `:` comments, multi-line data joined with `\n`, dispatch on blank line, CR/LF/CRLF).
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    has_data: bool,
}

impl SseParser {
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<SseEvent>) {
        self.buf.extend_from_slice(chunk);
        loop {
            let Some(i) = self.buf.iter().position(|b| *b == b'\n' || *b == b'\r') else { break };
            // A lone CR at the end might be the first half of CRLF: wait for more bytes.
            if self.buf[i] == b'\r' && i + 1 == self.buf.len() {
                break;
            }
            let skip = if self.buf[i] == b'\r' && self.buf.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
            let line: Vec<u8> = self.buf.drain(..i + skip).take(i).collect();
            self.line(&String::from_utf8_lossy(&line), out);
        }
    }

    /// End of stream: a final CR terminates its line; an undispatched event is discarded.
    pub fn finish(&mut self, out: &mut Vec<SseEvent>) {
        if self.buf.last() == Some(&b'\r') {
            self.feed(b"\n", out);
        }
    }

    fn line(&mut self, l: &str, out: &mut Vec<SseEvent>) {
        if l.is_empty() {
            if self.has_data {
                out.push(SseEvent { event: self.event.take(), data: self.data.join("\n") });
            }
            self.event = None;
            self.data.clear();
            self.has_data = false;
            return;
        }
        if l.starts_with(':') {
            return;
        }
        let (f, v) = match l.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (l, ""),
        };
        match f {
            "event" => self.event = Some(v.to_string()),
            "data" => {
                self.data.push(v.to_string());
                self.has_data = true;
            }
            _ => {}
        }
    }
}

/// Consume a Responses event stream. `on_event` sees every parsed event object (deltas, tool
/// calls, …). Success is only `response.completed`; its `response` object is returned.
/// `abort` is checked between reads; when set the stream is dropped with code `aborted`.
pub fn consume_stream(body: &mut dyn Read, abort: Option<&AtomicBool>, on_event: &mut dyn FnMut(&Json)) -> Result<Json> {
    let mut p = SseParser::default();
    let mut evs = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if abort.map(|a| a.load(Ordering::Relaxed)).unwrap_or(false) {
            return Err(Error::new("aborted", "request aborted"));
        }
        let n = match body.read(&mut buf) {
            Ok(0) => {
                p.finish(&mut evs);
                0
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::new("stream_interrupted", e.to_string())),
        };
        p.feed(&buf[..n], &mut evs);
        for ev in evs.drain(..) {
            if ev.data == "[DONE]" {
                continue;
            }
            let j = Json::parse(&ev.data).map_err(|e| Error::new("invalid_stream", format!("bad event JSON: {}", e)))?;
            if !j.is_obj() {
                continue;
            }
            on_event(&j);
            let ty = j.str("type").or(ev.event.as_deref()).unwrap_or("");
            match ty {
                "response.completed" => return Ok(j.get("response").cloned().unwrap_or(Json::Null)),
                "response.failed" => {
                    return Err(stream_error(j.get("response").and_then(|r| r.get("error")), "response_failed"))
                }
                "response.incomplete" => {
                    let reason = j
                        .get("response")
                        .and_then(|r| r.get("incomplete_details"))
                        .and_then(|d| d.str("reason"))
                        .unwrap_or("unknown");
                    return Err(Error::new("response_incomplete", format!("response incomplete: {}", reason)));
                }
                "error" => return Err(stream_error(j.get("error").or(Some(&j)), "stream_error")),
                _ => {}
            }
        }
        if n == 0 {
            return Err(Error::new("stream_interrupted", "stream ended without response.completed"));
        }
    }
}

/// POST `{base_url}/responses` with `stream:true` and consume the SSE stream.
pub fn stream_response(
    t: &dyn Transport,
    base_url: &str,
    access_token: &str,
    account_id: Option<&str>,
    body: &Json,
    abort: Option<&AtomicBool>,
    on_event: &mut dyn FnMut(&Json),
) -> Result<Json> {
    let resp = t
        .send(Request {
            method: "POST",
            url: responses_url(base_url),
            headers: auth_headers(access_token, account_id, "text/event-stream", true),
            body: body.to_string().into_bytes(),
        })
        .map_err(Error::net)?;
    if resp.status != 200 {
        let (st, text) = resp.read_text(1 << 20)?;
        let j = Json::parse(&text).unwrap_or(Json::Null);
        return Err(api_error(st, &j, &text));
    }
    if let Some(ct) = resp.header("content-type") {
        if !ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/event-stream") {
            return Err(Error::new("invalid_stream", format!("unexpected content-type {}", ct)));
        }
    }
    let mut body = resp.body;
    consume_stream(&mut body, abort, on_event)
}
