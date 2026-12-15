//! The Responses request codex sends (`core/src/client.rs::build_responses_request`,
//! `codex-api/src/common.rs::ResponsesApiRequest`) and the providers it goes to.
//!
//! History is kept as Responses items in codex's serde field order (`protocol/src/models.rs`
//! `ResponseItem`), so a request body is the history plus a fixed envelope:
//! `model, stream, input, tools, tool_choice, parallel_tool_calls, reasoning, store, include,
//! prompt_cache_key, text`. codex's `client_metadata` (installation id, turn metadata — codex's own
//! telemetry) is not sent.
//!
//! Providers:
//! - [`ApiKey`]: `POST {base}/responses` with `Authorization: Bearer <OPENAI_API_KEY>`.
//! - [`ChatGpt`]: the user's ChatGPT plan through Sign in with ChatGPT (`mh-siwc`): the same body,
//!   tools grouped in one namespace (the plan route's preview limitations), sent by
//!   `Siwc::stream` to the public Responses API.

use mh_core::json::Json;
use std::sync::atomic::AtomicBool;

pub const USER_AGENT: &str = concat!("minimal-harness-codex/", env!("CARGO_PKG_VERSION"));

/// A failed request: the message for the user and whether codex would retry it.
#[derive(Debug, Clone)]
pub struct Fail {
    pub msg: String,
    pub retry: bool,
    pub aborted: bool,
    /// `context_length_exceeded`.
    pub too_long: bool,
}

impl Fail {
    pub fn new(msg: impl Into<String>, retry: bool) -> Fail {
        Fail { msg: msg.into(), retry, aborted: false, too_long: false }
    }
}

pub trait Backend: Send + Sync {
    /// Short name for `session.started` (`openai` / `chatgpt`).
    fn name(&self) -> &str;
    /// codex `provider.is_openai()`: other providers get `encrypted_content` stripped from
    /// non-reasoning items.
    fn is_openai(&self) -> bool {
        true
    }
    /// Stream one request; `on` sees every SSE event object; returns the `response` object of
    /// `response.completed`.
    fn stream(&self, body: &Json, abort: &AtomicBool, on: &mut dyn FnMut(&Json)) -> Result<Json, Fail>;
}

fn user_agent() -> String {
    format!("{} ({}; {})", USER_AGENT, std::env::consts::OS, std::env::consts::ARCH)
}

fn dump(path: &Option<String>, body: &Json) {
    if let Some(p) = path {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{}", body.to_string());
        }
    }
}

fn siwc_fail(e: mh_siwc::Error) -> Fail {
    let too_long = e.code == "context_length_exceeded";
    let retry = !too_long
        && (e.is_retryable() || e.code == "stream_interrupted" || e.code == "server_error" || matches!(e.status, Some(s) if s >= 500) || (e.status == Some(429) && !e.code.contains("usage_limit") && !e.code.contains("insufficient_quota")));
    Fail { msg: e.to_string(), retry, aborted: e.code == "aborted", too_long }
}

/// OpenAI API key.
pub struct ApiKey {
    pub base_url: String,
    pub api_key: String,
    pub proxy: Option<String>,
    pub dump: Option<String>,
}

impl Backend for ApiKey {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, body: &Json, abort: &AtomicBool, on: &mut dyn FnMut(&Json)) -> Result<Json, Fail> {
        dump(&self.dump, body);
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let data = body.to_string();
        let req = mh_core::http::Request {
            method: "POST",
            url: &url,
            headers: vec![
                ("authorization", format!("Bearer {}", self.api_key)),
                ("content-type", "application/json".into()),
                ("accept", "text/event-stream".into()),
                ("user-agent", user_agent()),
            ],
            body: data.as_bytes(),
            proxy: self.proxy.as_deref(),
            // codex `stream_idle_timeout_ms` default
            timeout: std::time::Duration::from_secs(300),
        };
        let resp = mh_core::http::send(&req).map_err(|e| Fail::new(format!("stream error: {}", e), true))?;
        if resp.status != 200 {
            let status = resp.status;
            let text = resp.read_all(1 << 20).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            let j = Json::parse(&text).unwrap_or(Json::Null);
            let e = mh_siwc::responses::api_error(status, &j, &text);
            let mut f = siwc_fail(e);
            f.msg = format!("unexpected status {}: {}", status, f.msg);
            return Err(f);
        }
        let mut b = resp.body;
        mh_siwc::responses::consume_stream(&mut b, Some(abort), on).map_err(siwc_fail)
    }
}

/// The namespace the plan route groups the tools in.
pub const NAMESPACE: &str = "functions";
const NAMESPACE_DESC: &str = "Tools of the local coding agent; they run on the user's machine.";

/// ChatGPT plan (Sign in with ChatGPT).
pub struct ChatGpt {
    pub siwc: mh_siwc::Siwc,
    pub account: Option<String>,
    pub dump: Option<String>,
}

/// The body for the plan route: tools grouped in one namespace ("Group function/custom tools in
/// namespaces or supply them through additional_tools input items"), fields the preview rejects
/// dropped (`responses::request_body`'s list).
pub fn chatgpt_body(body: &Json) -> Json {
    const UNSUPPORTED: &[&str] = &["background", "conversation", "max_output_tokens", "max_tool_calls", "metadata", "moderation", "prompt", "prompt_cache_retention", "safety_identifier", "temperature", "top_logprobs", "top_p", "truncation", "user", "previous_response_id", "client_metadata", "service_tier"];
    let mut out = Json::obj();
    if let Json::Obj(m) = body {
        for (k, v) in m {
            if UNSUPPORTED.contains(&k.as_str()) {
                continue;
            }
            if k == "tools" {
                let tools = v.as_arr().cloned().unwrap_or_default();
                if tools.is_empty() {
                    continue;
                }
                let ns = Json::obj().with("type", "namespace").with("name", NAMESPACE).with("description", NAMESPACE_DESC).with("tools", Json::Arr(tools));
                out.set(k, Json::Arr(vec![ns]));
            } else {
                out.set(k, v.clone());
            }
        }
    }
    out
}

impl Backend for ChatGpt {
    fn name(&self) -> &str {
        "chatgpt"
    }

    fn stream(&self, body: &Json, abort: &AtomicBool, on: &mut dyn FnMut(&Json)) -> Result<Json, Fail> {
        let b = chatgpt_body(body);
        dump(&self.dump, &b);
        self.siwc.stream(self.account.as_deref(), &b, Some(abort), on).map_err(|e| {
            let d = mh_siwc::provider::describe(&e);
            let mut f = siwc_fail(e);
            f.msg = d;
            f
        })
    }
}

// ------------------------------------------------------------------ items

fn opt(out: &mut Json, it: &Json, k: &str) {
    if let Some(v) = it.get(k) {
        if !matches!(v, Json::Null) {
            out.set(k, v.clone());
        }
    }
}

/// An output item as codex records and replays it (`ResponseItem` serde order); None for item
/// types codex does not replay.
pub fn normalize(it: &Json) -> Option<Json> {
    let ty = it.str("type")?;
    let mut o = Json::obj().with("type", ty);
    match ty {
        "message" => {
            opt(&mut o, it, "encrypted_content");
            opt(&mut o, it, "status");
            opt(&mut o, it, "id");
            o.set("role", it.str("role").unwrap_or("assistant"));
            let mut content = Vec::new();
            for c in it.get("content").and_then(|c| c.as_arr()).map(|v| v.as_slice()).unwrap_or(&[]) {
                match c.str("type").unwrap_or("") {
                    "output_text" => {
                        let mut x = Json::obj().with("type", "output_text").with("text", c.str("text").unwrap_or(""));
                        opt(&mut x, c, "annotations");
                        opt(&mut x, c, "logprobs");
                        content.push(x);
                    }
                    "input_text" => content.push(Json::obj().with("type", "input_text").with("text", c.str("text").unwrap_or(""))),
                    // refusals are recorded as text by codex's stream mapping
                    "refusal" => content.push(Json::obj().with("type", "output_text").with("text", c.str("refusal").unwrap_or(""))),
                    _ => {}
                }
            }
            o.set("content", Json::Arr(content));
            opt(&mut o, it, "phase");
        }
        "reasoning" => {
            opt(&mut o, it, "id");
            let summary: Vec<Json> = it.get("summary").and_then(|s| s.as_arr()).map(|v| v.iter().map(|s| Json::obj().with("type", "summary_text").with("text", s.str("text").unwrap_or(""))).collect()).unwrap_or_default();
            o.set("summary", Json::Arr(summary));
            match it.get("content").and_then(|c| c.as_arr()) {
                Some(c) if c.iter().any(|x| x.str("type") == Some("reasoning_text")) => {
                    o.set("content", Json::Arr(c.iter().map(|x| Json::obj().with("type", x.str("type").unwrap_or("text")).with("text", x.str("text").unwrap_or(""))).collect()));
                }
                Some(_) => {}
                None => o.set("content", Json::Null),
            }
            o.set("encrypted_content", it.get("encrypted_content").cloned().unwrap_or(Json::Null));
        }
        "function_call" => {
            opt(&mut o, it, "encrypted_content");
            opt(&mut o, it, "status");
            opt(&mut o, it, "id");
            o.set("name", it.str("name").unwrap_or(""));
            opt(&mut o, it, "namespace");
            o.set("arguments", it.str("arguments").unwrap_or(""));
            o.set("call_id", it.str("call_id").unwrap_or(""));
        }
        "custom_tool_call" => {
            opt(&mut o, it, "encrypted_content");
            opt(&mut o, it, "id");
            opt(&mut o, it, "status");
            o.set("call_id", it.str("call_id").unwrap_or(""));
            o.set("name", it.str("name").unwrap_or(""));
            opt(&mut o, it, "namespace");
            o.set("input", it.str("input").unwrap_or(""));
        }
        _ => return None,
    }
    Some(o)
}

pub fn input_text(t: &str) -> Json {
    Json::obj().with("type", "input_text").with("text", t)
}

/// A history message item `{type, id, role, content}`.
pub fn message(id: &str, role: &str, content: Vec<Json>) -> Json {
    Json::obj().with("type", "message").with("id", id).with("role", role).with("content", Json::Arr(content))
}

/// `function_call_output` / `custom_tool_call_output` (ids `fco_` / `ctco_` + v7).
pub fn tool_output(custom: bool, call_id: &str, output: Json) -> Json {
    let (ty, kind) = if custom { ("custom_tool_call_output", "ctco") } else { ("function_call_output", "fco") };
    Json::obj().with("type", ty).with("id", crate::ids::item(kind)).with("call_id", call_id).with("output", output)
}

/// The text of an assistant message item (`content_items_to_text` for output text).
pub fn message_text(it: &Json) -> Option<String> {
    if it.str("type") != Some("message") {
        return None;
    }
    let parts: Vec<&str> = it.get("content")?.as_arr()?.iter().filter_map(|c| c.str("text")).filter(|t| !t.is_empty()).collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// Request parameters beyond the input.
pub struct Params<'a> {
    pub model: &'a str,
    pub tools: &'a Json,
    pub effort: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub verbosity: Option<&'a str>,
    pub prompt_cache_key: &'a str,
    pub is_openai: bool,
}

/// The request body for `input` (already including the base-instructions prefix).
pub fn body(p: &Params, input: &[Json]) -> Json {
    let input: Vec<Json> = if p.is_openai {
        input.to_vec()
    } else {
        input
            .iter()
            .map(|it| {
                let mut it = it.clone();
                if it.str("type") != Some("reasoning") {
                    if let Json::Obj(m) = &mut it {
                        m.retain(|(k, _)| k != "encrypted_content");
                    }
                }
                it
            })
            .collect()
    };
    let mut reasoning = Json::obj();
    if let Some(e) = p.effort {
        reasoning.set("effort", e);
    }
    if let Some(s) = p.summary {
        reasoning.set("summary", s);
    }
    let mut b = Json::obj().with("model", p.model).with("stream", true).with("input", Json::Arr(input));
    if p.tools.as_arr().map(|a| !a.is_empty()).unwrap_or(false) {
        b.set("tools", p.tools.clone());
    }
    b = b.with("tool_choice", "auto").with("parallel_tool_calls", true).with("reasoning", reasoning).with("store", false).with("include", Json::Arr(vec![Json::from("reasoning.encrypted_content")])).with("prompt_cache_key", p.prompt_cache_key);
    if let Some(v) = p.verbosity {
        b.set("text", Json::obj().with("verbosity", v));
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_order() {
        let r = Json::parse(r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Look first."}],"encrypted_content":"ENC_ONE","status":"completed"}"#).unwrap();
        assert_eq!(normalize(&r).unwrap().to_string(), r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Look first."}],"content":null,"encrypted_content":"ENC_ONE"}"#);
        let f = Json::parse(r#"{"type":"function_call","id":"fc_1","call_id":"call_1","name":"exec_command","arguments":"{}","status":"completed"}"#).unwrap();
        assert_eq!(normalize(&f).unwrap().to_string(), r#"{"type":"function_call","status":"completed","id":"fc_1","name":"exec_command","arguments":"{}","call_id":"call_1"}"#);
        let m = Json::parse(r#"{"type":"message","role":"assistant","id":"msg_2","content":[{"type":"output_text","text":"x","annotations":[]}],"status":"completed"}"#).unwrap();
        assert_eq!(normalize(&m).unwrap().to_string(), r#"{"type":"message","status":"completed","id":"msg_2","role":"assistant","content":[{"type":"output_text","text":"x","annotations":[]}]}"#);
        let c = Json::parse(r#"{"type":"custom_tool_call","id":"ctc_2","call_id":"call_2","name":"apply_patch","input":"p","status":"completed"}"#).unwrap();
        assert_eq!(normalize(&c).unwrap().to_string(), r#"{"type":"custom_tool_call","id":"ctc_2","status":"completed","call_id":"call_2","name":"apply_patch","input":"p"}"#);
    }

    #[test]
    fn plan_route_body() {
        let b = Json::parse(r#"{"model":"m","stream":true,"input":[],"tools":[{"type":"function","name":"a"},{"type":"custom","name":"b"}],"store":false,"client_metadata":{}}"#).unwrap();
        assert_eq!(chatgpt_body(&b).to_string(), format!(r#"{{"model":"m","stream":true,"input":[],"tools":[{{"type":"namespace","name":"functions","description":"{}","tools":[{{"type":"function","name":"a"}},{{"type":"custom","name":"b"}}]}}],"store":false}}"#, NAMESPACE_DESC));
    }
}
