//! Model catalog and Responses API streaming per
//! <https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference>.

use crate::error::{Error, Result};
use crate::json::Json;
use crate::transport::{send, send_json, Request, Transport};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MODELS_URL: &str = "https://api.openai.com/v1/models";
pub const RESPONSES_URL: &str = "https://api.openai.com/v1/responses";

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub slug: String,
    pub display_name: String,
}

/// `models[]` entries with `visibility == "list"`, server order preserved.
pub fn parse_models(j: &Json) -> Result<Vec<Model>> {
    let arr = j.get("models").and_then(|m| m.as_arr()).ok_or_else(|| Error::new("invalid_model_catalog", "missing models array"))?;
    let ok = |s: &&str| !s.is_empty() && s.len() <= 200;
    Ok(arr
        .iter()
        .filter(|m| m.str("visibility") == Some("list"))
        .filter_map(|m| {
            Some(Model { slug: m.str("slug").filter(ok)?.to_string(), display_name: m.str("display_name").filter(ok)?.to_string() })
        })
        .collect())
}

pub fn list_models(t: &dyn Transport, access_token: &str) -> Result<Vec<Model>> {
    let (status, j, raw) = send_json(
        t,
        Request {
            method: "GET",
            url: MODELS_URL.into(),
            headers: vec![("authorization", format!("Bearer {}", access_token)), ("accept", "application/json".into())],
            body: vec![],
        },
    )?;
    if status != 200 {
        return Err(api_error(status, &j, &raw));
    }
    parse_models(&j)
}

/// Error from a non-2xx API response: structured `{"error":{code,message,param}}` or the
/// admission-layer `{"detail": "..."}` (errors-and-recovery § Before a stream opens).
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
    Error { code, message: msg, status: Some(status), param: e.and_then(|e| e.str("param")).map(String::from) }
}

fn stream_error(obj: Option<&Json>, fallback: &str) -> Error {
    let code = obj.and_then(|o| o.str("code")).unwrap_or(fallback);
    let msg = obj.and_then(|o| o.str("message")).unwrap_or("response failed");
    let mut e = Error::new(code, msg);
    e.param = obj.and_then(|o| o.str("param")).map(String::from);
    e
}

/// Build a request body: caller fields, then the flow's mandatory `store:false, stream:true`.
/// Fields the preview rejects (see preview-limitations) are dropped rather than sent.
pub fn request_body(model: &str, input: Json, instructions: Option<&str>, extra: Vec<(String, Json)>) -> Json {
    const UNSUPPORTED: &[&str] = &[
        "background", "conversation", "max_output_tokens", "max_tool_calls", "metadata", "moderation", "multi_agent",
        "prompt", "prompt_cache_retention", "safety_identifier", "temperature", "top_logprobs", "top_p", "truncation",
        "user", "previous_response_id", "store", "stream", "model", "input", "instructions",
    ];
    let mut b = Json::obj().with("model", model).with("input", input);
    if let Some(i) = instructions {
        b.set("instructions", i);
    }
    for (k, v) in extra {
        if !UNSUPPORTED.contains(&k.as_str()) {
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

/// POST /v1/responses with `stream:true` and consume the stream.
pub fn stream_response(t: &dyn Transport, access_token: &str, body: &Json, abort: Option<&AtomicBool>, on_event: &mut dyn FnMut(&Json)) -> Result<Json> {
    let resp = send(
        t,
        Request {
            method: "POST",
            url: RESPONSES_URL.into(),
            headers: vec![
                ("authorization", format!("Bearer {}", access_token)),
                ("content-type", "application/json".into()),
                ("accept", "text/event-stream".into()),
            ],
            body: body.to_string().into_bytes(),
        },
    )?;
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
