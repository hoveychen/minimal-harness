//! DeepSeek wire protocols. `Messages` mirrors dsh 0.2.1's Anthropic-compatible route
//! (`POST {base}/v1/messages`), `Chat` mirrors the earlier OpenAI-compatible route
//! (`POST {base}/chat/completions`, packages/llm/llm-deepseek/src/serialize.ts).

use mh_core::http;
use mh_core::json::Json;
use mh_core::msg::{Block, Image, Msg, Part, Reply, Stop, Usage, ABORTED};
use mh_core::provider::{Ev, Provider, Purpose, Req, SearchResult, Source};
use mh_core::util::sleep_unless_aborted;
use std::io::{BufRead, BufReader};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Protocol {
    Messages,
    #[cfg(feature = "chat")]
    Chat,
}

/// dsh-llm `resolveRetryPolicy` normal mode: 5 retries, exponential backoff 500 ms .. 10 s with 10 %
/// jitter; a provider `Retry-After` within the cap replaces the local delay.
pub const MAX_RETRIES: u32 = 5;
const RETRY_INITIAL_MS: u64 = 500;
const RETRY_MAX_MS: u64 = 10_000;

pub(crate) fn backoff_ms(retry: u32, retry_after: Option<&str>) -> u64 {
    if let Some(s) = retry_after.and_then(|v| v.trim().parse::<f64>().ok()).filter(|s| *s >= 0.0 && *s * 1000.0 <= RETRY_MAX_MS as f64) {
        return (s * 1000.0) as u64;
    }
    let base = (RETRY_INITIAL_MS << (retry - 1).min(16)).min(RETRY_MAX_MS) as f64;
    let j = (mh_core::util::rand64() % 2001) as f64 / 1000.0 - 1.0; // -1 ..= 1
    (base * (1.0 + 0.1 * j)) as u64
}

fn text_block(t: &str) -> Json {
    Json::obj().with("type", "text").with("text", t)
}

/// dsh-llm-deepseek `serialize()`: an inline request image.
fn image_block(im: &Image) -> Json {
    Json::obj().with("type", "image").with("source", Json::obj().with("type", "base64").with("media_type", im.media_type.as_str()).with("data", im.data.as_str()))
}

fn tool_input(raw: &str) -> Json {
    match Json::parse(raw) {
        Ok(v) if v.is_obj() => v,
        _ => Json::obj(),
    }
}

/// Anthropic-compatible body, field order and block rules as in dsh-llm-deepseek 0.2.1 `serialize()`.
pub fn body_messages(model: &str, r: &Req) -> Json {
    let mut msgs: Vec<(String, Vec<Json>)> = Vec::new();
    // in-history system updates wait until just before the next assistant message (or the end)
    let mut pending_system: Vec<(String, Vec<Json>)> = Vec::new();
    for m in r.messages {
        if let Msg::System(t) = m {
            if !t.is_empty() {
                pending_system.push(("system".into(), vec![text_block(t)]));
            }
            continue;
        }
        if matches!(m, Msg::Assistant(_)) {
            msgs.append(&mut pending_system);
        }
        let (role, content): (&str, Vec<Json>) = match m {
            Msg::User(texts) => ("user", texts.iter().filter(|t| !t.is_empty()).map(|t| text_block(t)).collect()),
            Msg::UserParts(parts) => (
                "user",
                parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) if t.is_empty() => None,
                        Part::Text(t) => Some(text_block(t)),
                        Part::Image(im) => Some(image_block(im)),
                    })
                    .collect(),
            ),
            Msg::Assistant(blocks) => (
                "assistant",
                blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text(t) if t.is_empty() => None,
                        Block::Text(t) => Some(text_block(t)),
                        Block::Reasoning { text, sig } => {
                            let mut o = Json::obj().with("type", "thinking").with("thinking", text.as_str());
                            if let Some(s) = sig {
                                o.set("signature", s.as_str());
                            }
                            Some(o)
                        }
                        Block::ToolCall { id, name, args } => Some(
                            Json::obj().with("type", "tool_use").with("id", id.as_str()).with("name", name.as_str()).with("input", tool_input(args)),
                        ),
                    })
                    .collect(),
            ),
            Msg::Tool { id, content, is_error, parts } => {
                // dsh-llm-deepseek: images in a tool_result are base64 `image` blocks
                let c: Vec<Json> = if parts.is_empty() {
                    if content.is_empty() { vec![] } else { vec![text_block(content)] }
                } else {
                    parts
                        .iter()
                        .map(|p| match p {
                            Part::Text(t) => text_block(t),
                            Part::Image(im) => image_block(im),
                        })
                        .collect()
                };
                (
                    "user",
                    vec![Json::obj().with("type", "tool_result").with("tool_use_id", id.as_str()).with("content", c).with("is_error", *is_error)],
                )
            }
            Msg::System(_) => continue,
        };
        if content.is_empty() && !matches!(m, Msg::Tool { .. }) {
            continue;
        }
        match msgs.last_mut() {
            Some((pr, pc)) if pr == role => pc.extend(content),
            _ => msgs.push((role.to_string(), content)),
        }
    }
    msgs.append(&mut pending_system);
    let messages: Vec<Json> = msgs
        .into_iter()
        .map(|(role, mut content)| {
            if role == "user" {
                // tool results first, as dsh does
                let (mut tr, rest): (Vec<Json>, Vec<Json>) = content.drain(..).partition(|b| b.str("type") == Some("tool_result"));
                tr.extend(rest);
                content = tr;
            }
            Json::obj().with("role", role).with("content", content)
        })
        .collect();
    let mut body = Json::obj()
        .with("model", model)
        .with("stream", true)
        .with("messages", messages)
        .with("max_tokens", r.max_tokens)
        .with("thinking", Json::obj().with("type", if r.effort == "off" { "disabled" } else { "enabled" }));
    if r.effort != "off" {
        body.set("output_config", Json::obj().with("effort", r.effort));
    }
    if !r.system.is_empty() {
        body.set("system", r.system);
    }
    if !r.tools.is_empty() {
        let tools: Vec<Json> = r
            .tools
            .iter()
            .map(|t| Json::obj().with("name", t.name.as_str()).with("description", t.description.as_str()).with("input_schema", t.schema.clone()))
            .collect();
        body.set("tools", tools);
    }
    body
}

/// OpenAI-compatible body as in deepseek-harness packages/llm/llm-deepseek/src/serialize.ts.
#[cfg(feature = "chat")]
pub fn body_chat(model: &str, r: &Req) -> Json {
    let mut messages = Vec::new();
    if !r.system.is_empty() {
        messages.push(Json::obj().with("role", "system").with("content", r.system));
    }
    for m in r.messages {
        match m {
            Msg::User(texts) => messages.push(Json::obj().with("role", "user").with("content", texts.join("\n\n"))),
            Msg::UserParts(parts) => {
                let c: Vec<Json> = parts
                    .iter()
                    .map(|p| match p {
                        Part::Text(t) => Json::obj().with("type", "text").with("text", t.as_str()),
                        Part::Image(im) => Json::obj().with("type", "image_url").with("image_url", Json::obj().with("url", format!("data:{};base64,{}", im.media_type, im.data))),
                    })
                    .collect();
                messages.push(Json::obj().with("role", "user").with("content", c))
            }
            Msg::Assistant(blocks) => {
                let mut text = String::new();
                let mut reasoning = String::new();
                let mut calls = Vec::new();
                for b in blocks {
                    match b {
                        Block::Text(t) => text.push_str(t),
                        Block::Reasoning { text: t, .. } => reasoning.push_str(t),
                        Block::ToolCall { id, name, args } => calls.push(
                            Json::obj().with("id", id.as_str()).with("type", "function").with("function", Json::obj().with("name", name.as_str()).with("arguments", args.as_str())),
                        ),
                    }
                }
                let mut o = Json::obj().with("role", "assistant").with("content", text);
                if !calls.is_empty() && !reasoning.is_empty() {
                    o.set("reasoning_content", reasoning);
                }
                if !calls.is_empty() {
                    o.set("tool_calls", calls);
                }
                messages.push(o);
            }
            Msg::Tool { id, content, parts, .. } => {
                let text = if content.is_empty() { "(no output)" } else { content.as_str() };
                // DeepSeek's chat route takes content parts (text + image_url data URIs) in a tool
                // message; measured through the device gateway, 2026-12-14.
                let c: Json = if parts.is_empty() {
                    text.into()
                } else {
                    parts
                        .iter()
                        .map(|p| match p {
                            Part::Text(t) => Json::obj().with("type", "text").with("text", t.as_str()),
                            Part::Image(im) => Json::obj().with("type", "image_url").with("image_url", Json::obj().with("url", format!("data:{};base64,{}", im.media_type, im.data))),
                        })
                        .collect::<Vec<_>>()
                        .into()
                };
                messages.push(Json::obj().with("role", "tool").with("tool_call_id", id.as_str()).with("content", c))
            }
            Msg::System(t) if !t.is_empty() => messages.push(Json::obj().with("role", "system").with("content", t.as_str())),
            Msg::System(_) => {}
        }
    }
    let mut body = Json::obj().with("model", model).with("messages", messages).with("stream", true).with("stream_options", Json::obj().with("include_usage", true));
    if r.effort == "off" {
        body.set("thinking", Json::obj().with("type", "disabled"));
    } else {
        body.set("thinking", Json::obj().with("type", "enabled"));
        body.set("reasoning_effort", if r.effort == "max" { "max" } else { "high" });
    }
    if !r.tools.is_empty() {
        let tools: Vec<Json> = r
            .tools
            .iter()
            .map(|t| {
                Json::obj().with("type", "function").with(
                    "function",
                    Json::obj().with("name", t.name.as_str()).with("description", t.description.as_str()).with("parameters", t.schema.clone()),
                )
            })
            .collect();
        body.set("tools", tools);
    }
    body.set("max_tokens", r.max_tokens);
    body
}

/// DeepSeek's official API (or a gateway in front of it that speaks the same routes).
#[derive(Clone)]
pub struct Client {
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Forward proxy for the LLM traffic (plain HTTP, absolute-form requests).
    pub proxy: Option<String>,
    /// When set, every request body is appended (one JSON per line) to this file.
    pub dump: Option<String>,
    pub user_agent: String,
}

impl Client {
    pub fn new(protocol: Protocol, base_url: &str, api_key: &str, model: &str) -> Client {
        Client { protocol, base_url: base_url.to_string(), api_key: api_key.to_string(), model: model.to_string(), proxy: None, dump: None, user_agent: format!("minimal-harness/{}", env!("CARGO_PKG_VERSION")) }
    }

    pub fn body(&self, r: &Req) -> Json {
        match self.protocol {
            Protocol::Messages => body_messages(&self.model, r),
            #[cfg(feature = "chat")]
            Protocol::Chat => body_chat(&self.model, r),
        }
    }
}

impl Provider for Client {
    fn model(&self) -> &str {
        &self.model
    }

    fn web_search(&self, query: &str) -> Result<SearchResult, String> {
        search_one(&SearchCfg::new(self.protocol, &self.base_url, &self.api_key, self.proxy.clone(), &self.user_agent), query)
    }

    fn stream(&self, r: &Req, on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
        let payload = self.body(r).to_string();
        if let Some(path) = &self.dump {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{}", payload);
            }
        }
        let base = self.base_url.trim_end_matches('/');
        let url = match self.protocol {
            Protocol::Messages => format!("{}/v1/messages", base),
            #[cfg(feature = "chat")]
            Protocol::Chat => format!("{}/chat/completions", base),
        };
        let mut headers = vec![
            ("user-agent", self.user_agent.clone()),
            ("content-type", "application/json".to_string()),
            ("accept", "text/event-stream".to_string()),
        ];
        match self.protocol {
            Protocol::Messages => {
                headers.push(("x-api-key", self.api_key.clone()));
                headers.push(("anthropic-version", "2023-06-01".to_string()));
            }
            #[cfg(feature = "chat")]
            Protocol::Chat => headers.push(("authorization", format!("Bearer {}", self.api_key))),
        }
        headers.push(("x-deepseek-harness-session-id", r.session.to_string()));
        if r.purpose == Purpose::Compaction {
            headers.push(("x-deepseek-harness-compact", "1".to_string()));
        }
        // dsh-llm-retry: a failed attempt (connect error, 429/5xx, or a stream that broke after the
        // headers: EOF, `bad chunk size`, read timeout, an SSE error event) is retried with the same
        // body; partial output of the failed attempt is dropped (it never reaches the history), and no
        // tool has run yet, so nothing is repeated but the request itself.
        let mut retry = 0;
        loop {
            let req = http::Request { method: "POST", url: &url, headers: headers.clone(), body: payload.as_bytes(), proxy: self.proxy.as_deref(), timeout: Duration::from_secs(300) };
            let (err, retry_after): (String, Option<String>) = match http::send(&req) {
                Err(e) => (format!("LLM 请求失败：{}", e), None),
                Ok(resp) if resp.status / 100 != 2 => {
                    let st = resp.status;
                    let ra = resp.header("retry-after").map(|s| s.to_string());
                    let raw = resp.read_all(1 << 20).unwrap_or_default();
                    let txt = String::from_utf8_lossy(&raw).to_string();
                    let msg = Json::parse(&txt).ok().and_then(|j| j.get("error").and_then(|e| e.str("message").map(|s| s.to_string()))).unwrap_or(txt);
                    let e = format!("LLM HTTP {}：{}", st, msg);
                    if st != 429 && st < 500 {
                        return Err(e);
                    }
                    (e, ra)
                }
                Ok(resp) => {
                    let r = match self.protocol {
                        Protocol::Messages => translate_messages(resp.body, r.abort, on),
                        #[cfg(feature = "chat")]
                        Protocol::Chat => translate_chat(resp.body, r.abort, on),
                    };
                    match r {
                        Ok(v) => return Ok(v),
                        Err(e) if e == ABORTED || e.starts_with("unsupported response block") => return Err(e),
                        Err(e) => (format!("LLM 流中断：{}", e), None),
                    }
                }
            };
            if r.abort.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(ABORTED.into());
            }
            retry += 1;
            if retry > MAX_RETRIES {
                return Err(format!("{}（已重试 {} 次）", err, MAX_RETRIES));
            }
            let delay = backoff_ms(retry, retry_after.as_deref());
            eprintln!("minimal-harness: LLM attempt failed ({}); retry {}/{} in {} ms", err, retry, MAX_RETRIES, delay);
            on(Ev::Retry { attempt: retry, max: MAX_RETRIES, delay_ms: delay, reason: &err });
            if !sleep_unless_aborted(delay, r.abort) {
                return Err(ABORTED.into());
            }
        }
    }
}

// ---------------------------------------------------------------- web search (dsh-web-search-deepseek)

const MAX_RESPONSE: usize = 5_000_000;

/// dsh-base sets `searchTimeoutMs` to 60000. dsh-web-search-deepseek defaults: model, max_tokens, max_uses.
const SEARCH_TIMEOUT_MS: u64 = 60_000;
const SEARCH_MODEL: &str = "deepseek-v4-flash";
const SEARCH_MAX_TOKENS: u64 = 4096;
const SEARCH_MAX_USES: u64 = 5;

/// Where the auxiliary search request goes: dsh posts to `{baseURL}/messages` with baseURL
/// `https://api.deepseek.com/anthropic/v1`; we use the conversation's endpoint (the device
/// gateway, which injects the key), i.e. the same `{base}/v1/messages` the Messages route uses.
#[derive(Clone)]
pub struct SearchCfg {
    pub endpoint: String,
    pub api_key: String,
    pub proxy: Option<String>,
    pub user_agent: String,
}

impl SearchCfg {
    pub fn new(protocol: Protocol, base: &str, api_key: &str, proxy: Option<String>, user_agent: &str) -> SearchCfg {
        let base = base.trim_end_matches('/');
        let endpoint = match protocol {
            Protocol::Messages => format!("{}/v1/messages", base),
            // DeepSeek's layout: /chat/completions beside /anthropic/v1/messages
            #[cfg(feature = "chat")]
            Protocol::Chat => format!("{}/anthropic/v1/messages", base),
        };
        SearchCfg { endpoint, api_key: api_key.to_string(), proxy, user_agent: user_agent.to_string() }
    }
}

fn nonempty(j: &Json, k: &str) -> Option<String> {
    j.str(k).filter(|s| !s.is_empty()).map(|s| s.to_string())
}

/// dsh `mapAnthropicResponse`: sources from every `web_search_tool_result` block, deduped by URL,
/// each joined with the first citation excerpt for its URL; no result block is an error.
pub fn map_response(resp: &Json) -> Result<SearchResult, String> {
    let empty = Vec::new();
    let blocks = resp.get("content").and_then(|c| c.as_arr()).unwrap_or(&empty);
    let results: Vec<&Json> = blocks.iter().filter(|b| b.str("type") == Some("web_search_tool_result")).collect();
    if results.is_empty() {
        return Err("DeepSeek returned no web_search_tool_result blocks; the request may not have triggered native web search".into());
    }
    let mut snippets: Vec<(String, String)> = Vec::new();
    for b in blocks.iter().filter(|b| b.str("type") == Some("text")) {
        for c in b.get("citations").and_then(|c| c.as_arr()).unwrap_or(&empty) {
            if let (Some(u), Some(t)) = (nonempty(c, "url"), nonempty(c, "cited_text")) {
                if !snippets.iter().any(|s| s.0 == u) {
                    snippets.push((u, t));
                }
            }
        }
    }
    let mut sources: Vec<Source> = Vec::new();
    for b in results {
        for it in b.get("content").and_then(|c| c.as_arr()).unwrap_or(&empty) {
            let Some(url) = nonempty(it, "url") else { continue };
            if it.str("type") != Some("web_search_result") || sources.iter().any(|s| s.url == url) {
                continue;
            }
            let snippet = snippets.iter().find(|s| s.0 == url).map(|s| s.1.clone());
            sources.push(Source { title: nonempty(it, "title"), snippet, published: nonempty(it, "page_age"), url });
        }
    }
    Ok(SearchResult { content: None, sources, truncated: false })
}

/// The body dsh-web-search-deepseek sends for one query.
pub fn search_body(query: &str) -> Json {
    Json::obj()
        .with("model", SEARCH_MODEL)
        .with("max_tokens", SEARCH_MAX_TOKENS)
        .with("messages", Json::Arr(vec![Json::obj().with("role", "user").with("content", Json::Arr(vec![Json::obj().with("type", "text").with("text", format!("Perform a web search for the query: {}", query))]))]))
        .with("tools", Json::Arr(vec![Json::obj().with("type", "web_search_20250305").with("name", "web_search").with("max_uses", SEARCH_MAX_USES)]))
        .with("thinking", Json::obj().with("type", "disabled"))
}

/// dsh `searchEndpointError`: failures after dispatch name the endpoint.
fn endpoint_error(endpoint: &str, message: &str) -> String {
    format!("{}\n\nThe web request used endpoint {}. Search endpoint configuration is separate from chat. If that endpoint is not intended, guide the user to Plugins > Built-in plugin settings > Web search, where they can change and save Messages API base URL. If that settings page is unavailable, the user can set web-search-deepseek.baseURL to a trusted DeepSeek endpoint. Only the user should choose or change the endpoint.", message, Json::Str(endpoint.to_string()).to_string())
}

/// One query: POST the Messages request and map its result blocks (dsh `DeepSeekSearchProvider.search`).
pub fn search_one(cfg: &SearchCfg, query: &str) -> Result<SearchResult, String> {
    let body = search_body(query).to_string();
    let req = http::Request {
        method: "POST",
        url: &cfg.endpoint,
        headers: vec![
            ("x-api-key", cfg.api_key.clone()),
            ("authorization", format!("Bearer {}", cfg.api_key)),
            ("anthropic-version", "2023-06-01".into()),
            ("content-type", "application/json".into()),
            ("accept", "application/json".into()),
            ("accept-encoding", "identity".into()),
            ("user-agent", cfg.user_agent.clone()),
        ],
        body: body.as_bytes(),
        proxy: cfg.proxy.as_deref(),
        timeout: Duration::from_millis(SEARCH_TIMEOUT_MS),
    };
    let resp = http::send(&req).map_err(|e| endpoint_error(&cfg.endpoint, &format!("DeepSeek search request failed: {}", e)))?;
    let status = resp.status;
    let raw = resp.read_all(MAX_RESPONSE).map_err(|e| endpoint_error(&cfg.endpoint, &format!("DeepSeek search request failed: {}", e)))?;
    let text = String::from_utf8_lossy(&raw);
    if (300..400).contains(&status) {
        // dsh fetches with `redirect: "error"`
        return Err(endpoint_error(&cfg.endpoint, "DeepSeek search request failed: TypeError: fetch failed"));
    }
    if !(200..300).contains(&status) {
        let mut m = format!("DeepSeek API error (HTTP {})", status);
        if let Ok(j) = Json::parse(&text) {
            let detail = match j.get("error") {
                Some(Json::Str(s)) => Some(s.clone()),
                Some(e) => e.str("message").map(|s| s.to_string()).or_else(|| j.str("message").map(|s| s.to_string())),
                None => j.str("message").map(|s| s.to_string()),
            };
            if let Some(d) = detail.filter(|d| !d.is_empty()) {
                m = format!("{}: {}", m, d);
            }
        }
        return Err(endpoint_error(&cfg.endpoint, &m));
    }
    let j = Json::parse(&text).map_err(|e| endpoint_error(&cfg.endpoint, &format!("DeepSeek returned an unprocessable response body: SyntaxError: {}", e)))?;
    map_response(&j).map_err(|e| endpoint_error(&cfg.endpoint, &e))
}

/// Minimal SSE framing: yields (event, data) on blank-line terminators.
fn sse<R: std::io::Read>(r: R, mut f: impl FnMut(&str, &str) -> Result<bool, String>) -> Result<(), String> {
    let mut br = BufReader::with_capacity(16 * 1024, r);
    let mut event = String::new();
    let mut data = String::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = br.read_until(b'\n', &mut line).map_err(|e| format!("stream read failed: {}", e))?;
        if n == 0 {
            return Err("流在完成前中断".into());
        }
        let l = String::from_utf8_lossy(&line);
        let l = l.trim_end_matches(['\n', '\r']);
        if l.is_empty() {
            if !data.is_empty() {
                if !f(&event, &data)? {
                    return Ok(());
                }
            }
            event.clear();
            data.clear();
            continue;
        }
        if l.starts_with(':') {
            continue;
        }
        let (k, v) = l.split_once(':').unwrap_or((l, ""));
        let v = v.strip_prefix(' ').unwrap_or(v);
        match k {
            "event" => event = v.to_string(),
            "data" => {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(v);
            }
            _ => {}
        }
    }
}

pub(crate) fn translate_messages<R: std::io::Read>(r: R, abort: &std::sync::atomic::AtomicBool, on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
    let mut blocks: Vec<(i64, Block)> = Vec::new();
    let mut usage = Usage::default();
    let mut input = 0u64;
    let mut stop = None;
    let mut done = false;
    let upd = |u: &Json, usage: &mut Usage, input: &mut u64| {
        if let Some(v) = u.num("input_tokens") {
            *input = v as u64;
        }
        if let Some(v) = u.num("cache_read_input_tokens") {
            usage.cache_hit = v as u64;
        }
        if let Some(v) = u.num("output_tokens") {
            usage.output = v as u64;
        }
    };
    sse(r, |_ev, data| {
        if abort.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(ABORTED.into());
        }
        let e = Json::parse(data).map_err(|e| format!("invalid SSE JSON: {}", e))?;
        let idx = e.num("index").unwrap_or(-1.0) as i64;
        match e.str("type").unwrap_or("") {
            "message_start" => {
                if let Some(u) = e.get("message").and_then(|m| m.get("usage")) {
                    upd(u, &mut usage, &mut input);
                }
            }
            "content_block_start" => {
                let cb = e.get("content_block").cloned().unwrap_or(Json::Null);
                let b = match cb.str("type").unwrap_or("") {
                    "text" => {
                        let t = cb.str("text").unwrap_or("").to_string();
                        if !t.is_empty() {
                            on(Ev::Text(&t));
                        }
                        Block::Text(t)
                    }
                    "thinking" => {
                        let t = cb.str("thinking").unwrap_or("").to_string();
                        if !t.is_empty() {
                            on(Ev::Reasoning(&t));
                        }
                        Block::Reasoning { text: t, sig: cb.str("signature").filter(|s| !s.is_empty()).map(|s| s.to_string()) }
                    }
                    "tool_use" => {
                        let id = cb.str("id").unwrap_or("").to_string();
                        let name = cb.str("name").unwrap_or("").to_string();
                        on(Ev::ToolStart { id: &id, name: &name });
                        Block::ToolCall { id, name, args: String::new() }
                    }
                    t => return Err(format!("unsupported response block {}", t)),
                };
                blocks.push((idx, b));
            }
            "content_block_delta" => {
                let d = e.get("delta").cloned().unwrap_or(Json::Null);
                if let Some((_, b)) = blocks.iter_mut().find(|(i, _)| *i == idx) {
                    match (d.str("type").unwrap_or(""), b) {
                        ("text_delta", Block::Text(t)) => {
                            let s = d.str("text").unwrap_or("");
                            t.push_str(s);
                            on(Ev::Text(s));
                        }
                        ("thinking_delta", Block::Reasoning { text, .. }) => {
                            let s = d.str("thinking").unwrap_or("");
                            text.push_str(s);
                            on(Ev::Reasoning(s));
                        }
                        ("signature_delta", Block::Reasoning { sig, .. }) => {
                            sig.get_or_insert_with(String::new).push_str(d.str("signature").unwrap_or(""));
                        }
                        ("input_json_delta", Block::ToolCall { args, .. }) => {
                            let s = d.str("partial_json").unwrap_or("");
                            args.push_str(s);
                            on(Ev::ToolArgs(s));
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(s) = e.get("delta").and_then(|d| d.str("stop_reason")) {
                    stop = Some(match s {
                        "tool_use" => Stop::ToolUse,
                        "max_tokens" => Stop::MaxTokens,
                        _ => Stop::End,
                    });
                }
                if let Some(u) = e.get("usage") {
                    upd(u, &mut usage, &mut input);
                }
            }
            "message_stop" => {
                done = true;
                return Ok(false);
            }
            "error" => {
                let m = e.get("error").and_then(|x| x.str("message")).unwrap_or("stream error");
                return Err(format!("LLM 流错误：{}", m));
            }
            _ => {}
        }
        Ok(true)
    })?;
    if !done {
        return Err("流在 message_stop 之前中断".into());
    }
    usage.prompt = input + usage.cache_hit;
    let blocks: Vec<Block> = blocks
        .into_iter()
        .map(|(_, b)| match b {
            Block::ToolCall { id, name, args } if args.is_empty() => Block::ToolCall { id, name, args: "{}".into() },
            b => b,
        })
        .collect();
    Ok(Reply { blocks, stop: stop.unwrap_or(Stop::End), usage })
}

#[cfg(feature = "chat")]
fn translate_chat<R: std::io::Read>(r: R, abort: &std::sync::atomic::AtomicBool, on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls: Vec<(String, String, String)> = Vec::new();
    let mut usage = Usage::default();
    let mut stop = Stop::End;
    sse(r, |_ev, data| {
        if abort.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(ABORTED.into());
        }
        if data == "[DONE]" {
            return Ok(false);
        }
        let e = Json::parse(data).map_err(|e| format!("invalid SSE JSON: {}", e))?;
        if let Some(u) = e.get("usage").filter(|u| u.is_obj()) {
            usage.prompt = u.num("prompt_tokens").unwrap_or(0.0) as u64;
            usage.cache_hit = u.num("prompt_cache_hit_tokens").unwrap_or(0.0) as u64;
            usage.output = u.num("completion_tokens").unwrap_or(0.0) as u64;
        }
        for c in e.get("choices").and_then(|c| c.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]) {
            if let Some(d) = c.get("delta") {
                if let Some(s) = d.str("reasoning_content") {
                    reasoning.push_str(s);
                    on(Ev::Reasoning(s));
                }
                if let Some(s) = d.str("content") {
                    text.push_str(s);
                    if !s.is_empty() {
                        on(Ev::Text(s));
                    }
                }
                for tc in d.get("tool_calls").and_then(|t| t.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]) {
                    let i = tc.num("index").unwrap_or(0.0) as usize;
                    while calls.len() <= i {
                        calls.push(Default::default());
                    }
                    let f = tc.get("function");
                    if let Some(id) = tc.str("id") {
                        calls[i].0 = id.to_string();
                    }
                    if let Some(n) = f.and_then(|f| f.str("name")) {
                        calls[i].1.push_str(n);
                        let (id, name) = (calls[i].0.clone(), calls[i].1.clone());
                        on(Ev::ToolStart { id: &id, name: &name });
                    }
                    if let Some(a) = f.and_then(|f| f.str("arguments")) {
                        calls[i].2.push_str(a);
                        on(Ev::ToolArgs(a));
                    }
                }
            }
            match c.str("finish_reason") {
                Some("tool_calls") => stop = Stop::ToolUse,
                Some("length") => stop = Stop::MaxTokens,
                _ => {}
            }
        }
        Ok(true)
    })?;
    let mut blocks = Vec::new();
    if !reasoning.is_empty() {
        blocks.push(Block::Reasoning { text: reasoning, sig: None });
    }
    if !text.is_empty() {
        blocks.push(Block::Text(text));
    }
    for (id, name, args) in calls {
        blocks.push(Block::ToolCall { id, name, args: if args.is_empty() { "{}".into() } else { args } });
    }
    if blocks.iter().any(|b| matches!(b, Block::ToolCall { .. })) && stop == Stop::End {
        stop = Stop::ToolUse;
    }
    Ok(Reply { blocks, stop, usage })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[allow(dead_code)]
    fn req<'a>(msgs: &'a [Msg], abort: &'a AtomicBool) -> Req<'a> {
        Req { system: "s", messages: msgs, tools: &[], max_tokens: 10, effort: "off", session: "s", purpose: Purpose::Step, abort }
    }

    #[test]
    #[cfg(feature = "chat")]
    fn tool_images() {
        let abort = AtomicBool::new(false);
        let call = Msg::Assistant(vec![Block::ToolCall { id: "c1".into(), name: "t".into(), args: "{}".into() }]);
        let plain = vec![Msg::User(vec!["q".into()]), call.clone(), Msg::Tool { id: "c1".into(), content: "out".into(), is_error: false, parts: vec![] }];
        let img = vec![Msg::User(vec!["q".into()]), call, Msg::Tool { id: "c1".into(), content: "out".into(), is_error: false, parts: vec![Part::Text("out".into()), Part::Image(Image { media_type: "image/png".into(), data: "QUJD".into() })] }];
        // no images: the same wire form as before images existed
        assert!(body_messages("m", &req(&plain, &abort)).to_string().contains(r#"{"type":"tool_result","tool_use_id":"c1","content":[{"type":"text","text":"out"}],"is_error":false}"#));
        assert!(body_chat("m", &req(&plain, &abort)).to_string().contains(r#"{"role":"tool","tool_call_id":"c1","content":"out"}"#));
        assert!(body_messages("m", &req(&img, &abort)).to_string().contains(
            r#"{"type":"tool_result","tool_use_id":"c1","content":[{"type":"text","text":"out"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}}],"is_error":false}"#
        ));
        assert!(body_chat("m", &req(&img, &abort)).to_string().contains(
            r#"{"role":"tool","tool_call_id":"c1","content":[{"type":"text","text":"out"},{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}}]}"#
        ));
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn sse_ev(t: &str, d: &str) -> String {
        format!("event: {}\ndata: {}\n\n", t, d)
    }

    /// Anthropic stream server: the first `breaks` requests get the headers and a partial stream,
    /// then the connection is cut mid-chunk (as the device gateway does on an upstream stall).
    fn server(breaks: usize) -> (u16, Arc<AtomicUsize>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let k = n2.fetch_add(1, Ordering::SeqCst);
                let mut s = s;
                let mut buf = vec![0u8; 1 << 16];
                let mut got = Vec::new();
                loop {
                    let r = s.read(&mut buf).unwrap_or(0);
                    got.extend_from_slice(&buf[..r]);
                    let txt = String::from_utf8_lossy(&got);
                    if let Some(i) = txt.find("\r\n\r\n") {
                        let cl: usize = txt.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                        if got.len() >= i + 4 + cl {
                            break;
                        }
                    }
                    if r == 0 {
                        break;
                    }
                }
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n");
                let mut evs = vec![
                    sse_ev("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"cache_read_input_tokens":0}}}"#),
                    sse_ev("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
                    sse_ev("content_block_delta", &format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"attempt{} "}}}}"#, k)),
                ];
                if k < breaks {
                    for e in &evs {
                        let _ = write!(s, "{:x}\r\n{}\r\n", e.len(), e);
                    }
                    let _ = write!(s, "40\r\nevent: content_block_del"); // cut inside a chunk
                    continue; // drop the connection
                }
                evs.push(sse_ev("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}"#));
                evs.push(sse_ev("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#));
                evs.push(sse_ev("message_stop", r#"{"type":"message_stop"}"#));
                for e in &evs {
                    let _ = write!(s, "{:x}\r\n{}\r\n", e.len(), e);
                }
                let _ = write!(s, "0\r\n\r\n");
            }
        });
        (port, n)
    }

    fn client(port: u16) -> Client {
        Client::new(Protocol::Messages, &format!("http://127.0.0.1:{}", port), "k", "m")
    }

    #[test]
    fn broken_stream_is_retried_and_partial_output_dropped() {
        let (port, n) = server(2);
        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["q".into()])];
        let r = Req { system: "s", messages: &msgs, tools: &[], max_tokens: 10, effort: "off", session: "s", purpose: Purpose::Step, abort: &abort };
        let mut seen = Vec::new();
        let reply = client(port)
            .stream(&r, &mut |e| match e {
                Ev::Text(t) => seen.push(t.to_string()),
                Ev::Retry { attempt, .. } => seen.push(format!("<retry {}>", attempt)),
                _ => {}
            })
            .expect("recovers");
        assert_eq!(n.load(Ordering::SeqCst), 3);
        assert_eq!(seen, ["attempt0 ", "<retry 1>", "attempt1 ", "<retry 2>", "attempt2 ", "done"]);
        // only the successful attempt's output is in the reply
        assert!(matches!(&reply.blocks[..], [Block::Text(t)] if t == "attempt2 done"), "{:?}", reply.blocks);
    }

    #[test]
    fn gives_up_after_five_retries() {
        let (port, n) = server(100);
        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["q".into()])];
        let r = Req { system: "s", messages: &msgs, tools: &[], max_tokens: 10, effort: "off", session: "s", purpose: Purpose::Step, abort: &abort };
        let t = std::time::Instant::now();
        let e = client(port).stream(&r, &mut |_| {}).err().unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 6);
        assert!(e.contains("已重试 5 次"), "{}", e);
        // 0.5 + 1 + 2 + 4 + 8 s, ±10 %
        let s = t.elapsed().as_secs_f64();
        assert!((13.0..18.0).contains(&s), "{} s", s);
    }
}

#[cfg(test)]
mod user_parts_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn user_parts_wire() {
        let abort = AtomicBool::new(false);
        let msgs = vec![
            Msg::UserParts(vec![Part::Text("Image \"a.png\" (sha256:x); request preview 1x1px.".into()), Part::Image(Image { media_type: "image/png".into(), data: "QUJD".into() }), Part::Text("describe".into())]),
            Msg::User(vec!["rc".into()]),
        ];
        let r = Req { system: "s", messages: &msgs, tools: &[], max_tokens: 10, effort: "off", session: "s", purpose: Purpose::Step, abort: &abort };
        assert!(body_messages("m", &r).to_string().contains(
            r#""messages":[{"role":"user","content":[{"type":"text","text":"Image \"a.png\" (sha256:x); request preview 1x1px."},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}},{"type":"text","text":"describe"},{"type":"text","text":"rc"}]}]"#
        ));
        #[cfg(feature = "chat")]
        assert!(body_chat("m", &r).to_string().contains(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}}"#));
    }
}
