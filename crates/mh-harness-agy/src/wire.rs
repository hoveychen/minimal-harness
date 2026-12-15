//! The request body agy 1.5.12 sends, minus the Cloud Code envelope (`project`, `requestId`,
//! `model`, `userAgent`, `requestType`) and the inner `labels` / `sessionId`: the public Gemini API
//! `generateContent` body (see `ref/agy-capture/*.requests.json`, field `request`).
//!
//! ```text
//! {"contents":[{"role","parts"}...],
//!  "systemInstruction":{"role":"user","parts":[{"text"}]},
//!  "tools":[{"functionDeclarations":[{"name","description","parameters"}]}, ...one object per tool],
//!  "generationConfig":{"maxOutputTokens":262144,"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"MEDIUM"}}}
//! ```
//!
//! History rules seen in the capture: thought text is not replayed with a function call (a text-only
//! reply replays it as one `thought` part), a `thoughtSignature` stays on
//! the part that carried it; every function call's response is its own content. agy puts the
//! `functionResponse` contents in role `model`; the public API's convention is role `user` (all
//! responses of one step in one content), which is our default — `fr_model` switches to agy's form.

use mh_core::json::Json;
use mh_core::msg::{Block, Image, Msg, Part};
use mh_core::provider::{Purpose, Req};

/// geminiChat.ts `SYNTHETIC_THOUGHT_SIGNATURE`: only for a function call that came without one
/// (the public API rejects an unsigned call of the current turn on Gemini 3+; agy never needs it).
pub const SYNTHETIC_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
/// agy `maxOutputTokens` for agent steps and for checkpoint requests.
pub const MAX_OUTPUT: u64 = 262144;
pub const CHECKPOINT_MAX_OUTPUT: u64 = 32768;

#[derive(Clone, Copy, Debug, Default)]
pub struct WireCfg {
    /// agy's form: each `functionResponse` in its own role-`model` content.
    pub fr_model: bool,
}

/// Effort -> `thinkingLevel` (agy: the effort suffix of the model, `gemini-4-neon-medium` -> MEDIUM).
pub fn thinking_level(effort: &str) -> &'static str {
    match effort {
        "off" | "minimal" => "MINIMAL",
        "low" => "LOW",
        "medium" | "" => "MEDIUM",
        _ => "HIGH",
    }
}

fn text_part(t: &str) -> Json {
    Json::obj().with("text", t)
}

fn image_part(im: &Image) -> Json {
    Json::obj().with("inlineData", Json::obj().with("data", im.data.as_str()).with("mimeType", im.media_type.as_str()))
}

fn content(role: &str, parts: Vec<Json>) -> Json {
    Json::obj().with("role", role).with("parts", Json::Arr(parts))
}

fn args_json(raw: &str) -> Json {
    match Json::parse(raw) {
        Ok(j @ Json::Obj(_)) => j,
        _ => Json::obj(),
    }
}

fn model_parts(blocks: &[Block]) -> Vec<Json> {
    let mut parts = Vec::new();
    // agy replays the thought text of a reply without a function call as one thought part
    // (captured once, a subagent's text answer); with a call it is dropped
    if !blocks.iter().any(|b| matches!(b, Block::ToolCall { .. })) {
        let t: String = blocks.iter().filter_map(|b| if let Block::Reasoning { text, .. } = b { Some(text.as_str()) } else { None }).collect();
        if !t.is_empty() {
            parts.push(Json::obj().with("text", t).with("thought", true));
        }
    }
    let mut sig: Option<&str> = None;
    for b in blocks {
        let mut p = match b {
            Block::Reasoning { text, sig: s } => {
                if text.is_empty() {
                    sig = s.as_deref().or(sig);
                }
                continue;
            }
            Block::Text(t) if t.is_empty() => continue,
            Block::Text(t) => text_part(t),
            Block::ToolCall { id, name, args } => Json::obj().with("functionCall", Json::obj().with("id", id.as_str()).with("name", name.as_str()).with("args", args_json(args))),
        };
        if let Some(s) = sig.take() {
            p.set("thoughtSignature", s);
        }
        parts.push(p);
    }
    if let Some(p) = parts.iter_mut().find(|p| p.get("functionCall").is_some()) {
        if p.get("thoughtSignature").is_none() {
            p.set("thoughtSignature", SYNTHETIC_THOUGHT_SIGNATURE);
        }
    }
    parts
}

fn user_parts(ps: &[Part]) -> Vec<Json> {
    ps.iter()
        .map(|p| match p {
            Part::Text(t) => text_part(t),
            Part::Image(im) => image_part(im),
        })
        .collect()
}

pub fn contents(messages: &[Msg], cfg: WireCfg) -> Vec<Json> {
    let mut out: Vec<Json> = Vec::new();
    let mut names: Vec<(String, String)> = Vec::new();
    // the open role-user content of function responses (public form)
    let mut open_fr = false;
    for m in messages {
        let fr = match m {
            Msg::Tool { id, content: text, is_error, parts } => {
                let name = names.iter().rev().find(|n| &n.0 == id).map(|n| n.1.as_str()).unwrap_or("generic_tool");
                let resp = if *is_error { Json::obj().with("error", text.as_str()) } else { Json::obj().with("output", text.as_str()) };
                let mut f = Json::obj().with("id", id.as_str()).with("name", name).with("response", resp);
                let media: Vec<Json> = parts.iter().filter_map(|p| if let Part::Image(im) = p { Some(image_part(im)) } else { None }).collect();
                if !media.is_empty() {
                    f = f.with("parts", Json::Arr(media));
                }
                Some(Json::obj().with("functionResponse", f))
            }
            _ => None,
        };
        if let Some(part) = fr {
            if cfg.fr_model {
                out.push(content("model", vec![part]));
            } else if open_fr {
                if let Some(Json::Obj(o)) = out.last_mut() {
                    if let Some((_, Json::Arr(ps))) = o.iter_mut().find(|e| e.0 == "parts") {
                        ps.push(part);
                    }
                }
            } else {
                out.push(content("user", vec![part]));
                open_fr = true;
            }
            continue;
        }
        open_fr = false;
        match m {
            Msg::User(texts) => out.push(content("user", texts.iter().map(|t| text_part(t)).collect())),
            Msg::UserParts(ps) => out.push(content("user", user_parts(ps))),
            Msg::System(s) => out.push(content("user", vec![text_part(s)])),
            Msg::Assistant(blocks) => {
                for b in blocks {
                    if let Block::ToolCall { id, name, .. } = b {
                        names.push((id.clone(), name.clone()));
                    }
                }
                let parts = model_parts(blocks);
                if !parts.is_empty() {
                    out.push(content("model", parts));
                }
            }
            Msg::Tool { .. } => {}
        }
    }
    out
}

/// The whole body for one request.
pub fn body(r: &Req, cfg: WireCfg) -> Json {
    let mut b = Json::obj().with("contents", Json::Arr(contents(r.messages, cfg)));
    if !r.system.is_empty() {
        b = b.with("systemInstruction", content("user", vec![text_part(r.system)]));
    }
    if !r.tools.is_empty() {
        let tools: Vec<Json> = r
            .tools
            .iter()
            .map(|t| Json::obj().with("functionDeclarations", Json::Arr(vec![Json::obj().with("name", t.name.as_str()).with("description", t.description.as_str()).with("parameters", t.schema.clone())])))
            .collect();
        b = b.with("tools", Json::Arr(tools));
    }
    let max = if r.max_tokens > 0 {
        r.max_tokens
    } else if r.purpose == Purpose::Compaction {
        CHECKPOINT_MAX_OUTPUT
    } else {
        MAX_OUTPUT
    };
    let thinking = Json::obj().with("includeThoughts", true).with("thinkingLevel", thinking_level(r.effort));
    b.with("generationConfig", Json::obj().with("maxOutputTokens", max).with("thinkingConfig", thinking))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn hist() -> Vec<Msg> {
        vec![
            Msg::User(vec!["u".into()]),
            Msg::Assistant(vec![Block::Reasoning { text: "thinking".into(), sig: None }, Block::Reasoning { text: String::new(), sig: Some("S1".into()) }, Block::ToolCall { id: "c1".into(), name: "read_file".into(), args: r#"{"Path":"/a"}"#.into() }, Block::ToolCall { id: "c2".into(), name: "read_file".into(), args: "{}".into() }]),
            Msg::Tool { id: "c1".into(), content: "ok".into(), is_error: false, parts: vec![] },
            Msg::Tool { id: "c2".into(), content: "bad".into(), is_error: true, parts: vec![] },
            Msg::Assistant(vec![Block::Reasoning { text: String::new(), sig: Some("S2".into()) }, Block::Text("done".into())]),
        ]
    }

    #[test]
    fn history_forms() {
        let c = contents(&hist(), WireCfg::default());
        let s: Vec<String> = c.iter().map(|x| x.to_string()).collect();
        assert_eq!(s[1], r#"{"role":"model","parts":[{"functionCall":{"id":"c1","name":"read_file","args":{"Path":"/a"}},"thoughtSignature":"S1"},{"functionCall":{"id":"c2","name":"read_file","args":{}}}]}"#);
        assert_eq!(s[2], r#"{"role":"user","parts":[{"functionResponse":{"id":"c1","name":"read_file","response":{"output":"ok"}}},{"functionResponse":{"id":"c2","name":"read_file","response":{"error":"bad"}}}]}"#);
        assert_eq!(s[3], r#"{"role":"model","parts":[{"text":"done","thoughtSignature":"S2"}]}"#);
        let m = contents(&hist(), WireCfg { fr_model: true });
        assert_eq!(m.len(), 5);
        assert_eq!(m[2].str("role"), Some("model"));
        assert_eq!(m[3].str("role"), Some("model"));
    }

    #[test]
    fn body_shape() {
        let abort = AtomicBool::new(false);
        let h = hist();
        let tools = vec![ToolDefLite::def("read_file")];
        let mut r = Req { system: "sys", messages: &h, tools: &tools, max_tokens: 0, effort: "low", session: "s", purpose: Purpose::Step, abort: &abort };
        let b = body(&r, WireCfg::default());
        assert_eq!(b.get("systemInstruction").unwrap().to_string(), r#"{"role":"user","parts":[{"text":"sys"}]}"#);
        assert_eq!(b.get("tools").unwrap().to_string(), r#"[{"functionDeclarations":[{"name":"read_file","description":"d","parameters":{"type":"OBJECT"}}]}]"#);
        assert_eq!(b.get("generationConfig").unwrap().to_string(), r#"{"maxOutputTokens":262144,"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"LOW"}}"#);
        r.purpose = Purpose::Compaction;
        assert_eq!(body(&r, WireCfg::default()).get("generationConfig").unwrap().num("maxOutputTokens"), Some(32768.0));
    }

    struct ToolDefLite;
    impl ToolDefLite {
        fn def(n: &str) -> mh_core::msg::ToolDef {
            mh_core::msg::ToolDef { name: n.into(), description: "d".into(), schema: Json::obj().with("type", "OBJECT") }
        }
    }
}
