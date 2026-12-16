//! The ChatGPT / Codex subscription provider: mh-core's [`Provider`] over the Codex Responses API
//! (`https://chatgpt.com/backend-api/codex/responses`) with the signed-in account's token.
//!
//! | harness request | Responses request |
//! |---|---|
//! | system prompt | `instructions` |
//! | in-history system update (`Msg::System`) | `{"type":"message","role":"developer"}` item |
//! | tools | one `{"type":"namespace","name":"harness"}` tool grouping every harness tool as `function` (`strict:false`); calls come back as `function_call` with `namespace` and are replayed with it |
//! | tool results | `function_call_output` (text, or `input_text`/`input_image` parts) |
//! | history | full history in `input` every time, `store:false`, `stream:true` |
//! | reasoning | `reasoning.effort` (off: omitted, low, high, max → `xhigh`), `summary:"auto"`; reasoning items are replayed with their `encrypted_content` (`include: ["reasoning.encrypted_content"]`) |

use crate::json::Json;
use crate::{responses, Error, Siwc};
use mh_core::msg::{Block, Msg, Part, Reply, Stop, ToolDef, Usage, ABORTED};
use mh_core::provider::{Ev, Provider, Purpose, Req};
use mh_core::util::sleep_unless_aborted;
use std::sync::atomic::Ordering;

/// The namespace every harness tool is declared in.
pub const NAMESPACE: &str = "harness";
const NAMESPACE_DESC: &str = "Tools of the local agent harness; they run on the user's machine.";

pub const MAX_RETRIES: u32 = 5;

pub struct ChatGpt {
    pub siwc: Siwc,
    pub model: String,
    /// Account selector (id, email, or `chatgpt_account_id`); default the active one.
    pub account: Option<String>,
    /// When set, every request body is appended (one JSON per line) to this file. Tokens are not
    /// part of the body.
    pub dump: Option<String>,
}

fn text_part(ty: &str, t: &str) -> Json {
    Json::obj().with("type", ty).with("text", t)
}

fn image_part(media_type: &str, data: &str) -> Json {
    Json::obj().with("type", "input_image").with("image_url", format!("data:{};base64,{}", media_type, data))
}

fn message(role: &str, content: Vec<Json>) -> Json {
    Json::obj().with("type", "message").with("role", role).with("content", Json::Arr(content))
}

/// Reasoning items are kept in `Block::Reasoning.sig` as `<item id>\n<encrypted_content>`.
fn pack_sig(id: &str, enc: &str) -> String {
    format!("{}\n{}", id, enc)
}

fn tool(t: &ToolDef) -> Json {
    Json::obj()
        .with("type", "function")
        .with("name", t.name.as_str())
        .with("description", t.description.as_str())
        .with("parameters", t.schema.clone())
        .with("strict", false)
}

fn effort(e: &str) -> Option<&'static str> {
    match e {
        "low" => Some("low"),
        "high" => Some("high"),
        "max" => Some("xhigh"),
        _ => None,
    }
}

/// The Responses request body for one harness request.
pub fn body(model: &str, r: &Req) -> Json {
    let mut input = Vec::new();
    for m in r.messages {
        match m {
            Msg::User(texts) => input.push(message("user", texts.iter().map(|t| text_part("input_text", t)).collect())),
            Msg::UserParts(parts) => input.push(message(
                "user",
                parts
                    .iter()
                    .map(|p| match p {
                        Part::Text(t) => text_part("input_text", t),
                        Part::Image(im) => image_part(&im.media_type, &im.data),
                    })
                    .collect(),
            )),
            Msg::System(t) => {
                if !t.is_empty() {
                    input.push(message("developer", vec![text_part("input_text", t)]))
                }
            }
            Msg::Assistant(blocks) => {
                let mut text: Vec<Json> = Vec::new();
                let flush = |text: &mut Vec<Json>, input: &mut Vec<Json>| {
                    if !text.is_empty() {
                        input.push(message("assistant", std::mem::take(text)));
                    }
                };
                for b in blocks {
                    match b {
                        Block::Text(t) => {
                            if !t.is_empty() {
                                text.push(text_part("output_text", t));
                            }
                        }
                        // without its encrypted content a reasoning item cannot be replayed statelessly
                        Block::Reasoning { text: summary, sig: Some(sig) } => {
                            flush(&mut text, &mut input);
                            let (id, enc) = sig.split_once('\n').unwrap_or((sig.as_str(), ""));
                            let summ = if summary.is_empty() { vec![] } else { vec![text_part("summary_text", summary)] };
                            let mut it = Json::obj().with("type", "reasoning").with("id", id).with("summary", Json::Arr(summ));
                            if !enc.is_empty() {
                                it.set("encrypted_content", enc);
                            }
                            input.push(it);
                        }
                        Block::Reasoning { sig: None, .. } => {}
                        Block::ToolCall { id, name, args } => {
                            flush(&mut text, &mut input);
                            input.push(
                                Json::obj()
                                    .with("type", "function_call")
                                    .with("call_id", id.as_str())
                                    .with("name", name.as_str())
                                    .with("namespace", NAMESPACE)
                                    .with("arguments", args.as_str()),
                            );
                        }
                    }
                }
                flush(&mut text, &mut input);
            }
            Msg::Tool { id, content, parts, .. } => {
                let output = if parts.is_empty() {
                    Json::from(content.as_str())
                } else {
                    Json::Arr(
                        parts
                            .iter()
                            .map(|p| match p {
                                Part::Text(t) => text_part("input_text", t),
                                Part::Image(im) => image_part(&im.media_type, &im.data),
                            })
                            .collect(),
                    )
                };
                input.push(Json::obj().with("type", "function_call_output").with("call_id", id.as_str()).with("output", output));
            }
        }
    }
    let mut extra: Vec<(String, Json)> = Vec::new();
    if !r.tools.is_empty() && r.purpose != Purpose::Aux {
        let ns = Json::obj()
            .with("type", "namespace")
            .with("name", NAMESPACE)
            .with("description", NAMESPACE_DESC)
            .with("tools", Json::Arr(r.tools.iter().map(tool).collect()));
        extra.push(("tools".into(), Json::Arr(vec![ns])));
    }
    if let Some(e) = effort(r.effort) {
        extra.push(("reasoning".into(), Json::obj().with("effort", e).with("summary", "auto")));
        extra.push(("include".into(), Json::Arr(vec![Json::from("reasoning.encrypted_content")])));
    }
    let system = if r.system.is_empty() { None } else { Some(r.system) };
    responses::request_body(model, Json::Arr(input), system, extra)
}

/// Collects one streamed response into a [`Reply`], forwarding deltas as [`Ev`]s.
#[derive(Default)]
struct Collect {
    items: Vec<Json>,
}

impl Collect {
    fn event(&mut self, j: &Json, on: &mut dyn FnMut(Ev)) {
        match j.str("type").unwrap_or("") {
            "response.output_text.delta" | "response.refusal.delta" => on(Ev::Text(j.str("delta").unwrap_or(""))),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => on(Ev::Reasoning(j.str("delta").unwrap_or(""))),
            "response.output_item.added" => {
                if let Some(it) = j.get("item").filter(|it| it.str("type") == Some("function_call")) {
                    on(Ev::ToolStart { id: it.str("call_id").unwrap_or(""), name: it.str("name").unwrap_or("") });
                }
            }
            "response.function_call_arguments.delta" => on(Ev::ToolArgs(j.str("delta").unwrap_or(""))),
            "response.output_item.done" => {
                if let Some(it) = j.get("item") {
                    self.items.push(it.clone());
                }
            }
            _ => {}
        }
    }

    fn reply(self, response: &Json) -> Reply {
        // the final `response.output` is authoritative when present; the streamed items otherwise
        let items = match response.get("output").and_then(|o| o.as_arr()) {
            Some(a) if !a.is_empty() => a.to_vec(),
            _ => self.items,
        };
        let mut blocks = Vec::new();
        let mut stop = Stop::End;
        for it in &items {
            match it.str("type").unwrap_or("") {
                "message" => {
                    let mut t = String::new();
                    for c in it.get("content").and_then(|c| c.as_arr()).map(|v| v.as_slice()).unwrap_or(&[]) {
                        if let Some(s) = c.str("text").or_else(|| c.str("refusal")) {
                            t.push_str(s);
                        }
                    }
                    if !t.is_empty() {
                        blocks.push(Block::Text(t));
                    }
                }
                "reasoning" => {
                    let parts: Vec<&str> = it
                        .get("summary")
                        .and_then(|s| s.as_arr())
                        .map(|v| v.as_slice())
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|s| s.str("text"))
                        .collect();
                    let sig = match (it.str("id"), it.str("encrypted_content")) {
                        (Some(id), Some(enc)) => Some(pack_sig(id, enc)),
                        _ => None,
                    };
                    blocks.push(Block::Reasoning { text: parts.join("\n\n"), sig });
                }
                "function_call" => {
                    stop = Stop::ToolUse;
                    blocks.push(Block::ToolCall {
                        id: it.str("call_id").unwrap_or("").into(),
                        name: it.str("name").unwrap_or("").into(),
                        args: it.str("arguments").unwrap_or("").into(),
                    });
                }
                _ => {}
            }
        }
        let u = response.get("usage");
        let n = |j: Option<&Json>, k: &str| j.and_then(|u| u.get(k)).and_then(|v| v.as_f64()).unwrap_or(0.0) as u64;
        let usage = Usage {
            prompt: n(u, "input_tokens"),
            cache_hit: n(u.and_then(|u| u.get("input_tokens_details")), "cached_tokens"),
            output: n(u, "output_tokens"),
        };
        Reply { blocks, stop, usage }
    }
}

fn retryable(e: &Error) -> bool {
    e.is_retryable()
        || e.code == "stream_interrupted"
        || matches!(e.status, Some(s) if s >= 500)
        || (e.status == Some(429) && !e.code.contains("usage_limit"))
}

fn backoff_ms(retry: u32) -> u64 {
    let base = (500u64 << (retry - 1).min(16)).min(10_000) as f64;
    let j = (mh_core::util::rand64() % 2001) as f64 / 1000.0 - 1.0;
    (base * (1.0 + 0.1 * j)) as u64
}

pub fn describe(e: &Error) -> String {
    let mut s = format!("ChatGPT: {}", e);
    if e.code.starts_with("subscription_sharing_usage") {
        s.push_str(" — see ChatGPT Settings → Usage: https://chatgpt.com/settings/usage");
    } else if matches!(e.code.as_str(), "not_signed_in" | "unknown_account" | "needs_reauth") || e.is_terminal_refresh() {
        s.push_str(" (sign in with `login`)");
    }
    s
}

impl Provider for ChatGpt {
    fn model(&self) -> &str {
        &self.model
    }

    fn stream(&self, r: &Req, on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
        let b = body(&self.model, r);
        if let Some(path) = &self.dump {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{}", b.to_string());
            }
        }
        let mut retry = 0;
        loop {
            let mut c = Collect::default();
            let res = self.siwc.stream(self.account.as_deref(), &b, Some(r.abort), &mut |j| c.event(j, on));
            let e = match res {
                Ok(resp) => return Ok(c.reply(&resp)),
                Err(e) => e,
            };
            if e.code == "aborted" || r.abort.load(Ordering::Relaxed) {
                return Err(ABORTED.into());
            }
            if !retryable(&e) {
                return Err(describe(&e));
            }
            retry += 1;
            if retry > MAX_RETRIES {
                return Err(format!("{} (retried {} times)", describe(&e), MAX_RETRIES));
            }
            let delay = backoff_ms(retry);
            let reason = describe(&e);
            on(Ev::Retry { attempt: retry, max: MAX_RETRIES, delay_ms: delay, reason: &reason });
            if !sleep_unless_aborted(delay, r.abort) {
                return Err(ABORTED.into());
            }
        }
    }
}

/// The model to use when none is configured: the first listed model of the account's catalog.
pub fn default_model(siwc: &Siwc, account: Option<&str>) -> Result<String, String> {
    let ms = siwc.models(account).map_err(|e| describe(&e))?;
    ms.first()
        .map(|m| m.slug.clone())
        .ok_or_else(|| "ChatGPT: the account's model list is empty".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Request, Response, Transport};
    use crate::{Account, AccountStatus, AuthProvider, Store};
    use mh_core::msg::Image;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;

    fn req<'a>(msgs: &'a [Msg], tools: &'a [ToolDef], effort: &'a str, purpose: Purpose, abort: &'a AtomicBool) -> Req<'a> {
        Req { system: "SYS", messages: msgs, tools, max_tokens: 99, effort, session: "s", purpose, abort }
    }

    #[test]
    fn body_mapping() {
        let abort = AtomicBool::new(false);
        let tools = [ToolDef { name: "read".into(), description: "d".into(), schema: Json::obj().with("type", "object") }];
        let img = Image { media_type: "image/png".into(), data: "AAAA".into() };
        let msgs = [
            Msg::User(vec!["hi".into()]),
            Msg::System("PLAN MODE".into()),
            Msg::Assistant(vec![
                Block::Reasoning { text: "".into(), sig: None },
                Block::Text("ok".into()),
                Block::ToolCall { id: "c1".into(), name: "read".into(), args: "{}".into() },
            ]),
            Msg::Tool { id: "c1".into(), content: "x".into(), is_error: false, parts: vec![Part::Text("x".into()), Part::Image(img)] },
        ];
        let b = body("m", &req(&msgs, &tools, "max", Purpose::Step, &abort));
        let s = b.to_string();
        assert!(
            s.starts_with(r#"{"model":"m","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},{"type":"message","role":"developer","content":[{"type":"input_text","text":"PLAN MODE"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},{"type":"function_call","call_id":"c1","name":"read","namespace":"harness","arguments":"{}"},{"type":"function_call_output","call_id":"c1","output":[{"type":"input_text","text":"x"},{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}],"instructions":"SYS","tools":[{"type":"namespace","name":"harness""#),
            "{}",
            s
        );
        assert!(
            s.ends_with(r#""reasoning":{"effort":"xhigh","summary":"auto"},"include":["reasoning.encrypted_content"],"store":false,"stream":true}"#),
            "{}",
            s
        );
        assert!(!s.contains("max_output_tokens") && !s.contains("99"));
        let aux = body("m", &req(&msgs[..1], &tools, "off", Purpose::Aux, &abort)).to_string();
        assert_eq!(
            aux,
            r#"{"model":"m","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"instructions":"SYS","store":false,"stream":true}"#
        );
    }

    struct Flaky(Arc<AtomicUsize>);
    impl Transport for Flaky {
        fn send(&self, req: Request) -> Result<Response, String> {
            assert_eq!(req.url, responses::RESPONSES_URL);
            assert!(req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer AT"));
            assert!(req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("chatgpt-account-id") && v == "acct_1"));
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let body = if n == 0 {
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"part\"}\n\n".to_string()
            } else {
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"whole\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"whole\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n".to_string()
            };
            Ok(Response::from_bytes(200, vec![("content-type".into(), "text/event-stream".into())], body.into_bytes()))
        }
    }

    #[test]
    fn broken_stream_is_retried() {
        let dir = std::env::temp_dir().join(format!("mh-siwc-prov-{}", mh_core::util::rand64()));
        let store = Store::new(&dir);
        let now = crate::unix_now();
        store
            .save(&Account {
                id: "u1".into(),
                provider: AuthProvider::Codex,
                email: Some("u1@example.com".into()),
                name: None,
                account_id: Some("acct_1".into()),
                plan: Some("Codex Plus".into()),
                access_token: "AT".into(),
                refresh_token: Some("RT".into()),
                id_token: None,
                expires_at: now + 3600,
                scopes: vec![],
                status: AccountStatus::Active,
                saved_at: now,
            })
            .unwrap();
        store.set_active("u1").unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let p = ChatGpt { siwc: Siwc::new(Box::new(Flaky(n.clone())), store), model: "m".into(), account: None, dump: None };
        let abort = AtomicBool::new(false);
        let msgs = [Msg::User(vec!["hi".into()])];
        let mut seen = Vec::new();
        let r = p
            .stream(&req(&msgs, &[], "off", Purpose::Step, &abort), &mut |e| match e {
                Ev::Text(t) => seen.push(t.to_string()),
                Ev::Retry { attempt, reason, .. } => seen.push(format!("<retry {} {}>", attempt, reason.contains("stream_interrupted"))),
                _ => {}
            })
            .unwrap();
        assert_eq!(seen, ["part", "<retry 1 true>", "whole"]);
        assert!(matches!(&r.blocks[..], [Block::Text(t)] if t == "whole"));
        assert_eq!((r.stop, r.usage.prompt, r.usage.output), (Stop::End, 5, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
