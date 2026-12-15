//! Request bodies, in the key order `@google/genai` 1.30.0 serializes them (captured from
//! gemini-cli; see `tests/fixtures/`):
//!
//! ```text
//! {"contents":[{"parts":[...],"role":"user"|"model"}...],
//!  "systemInstruction":{"parts":[{"text":...}],"role":"user"},
//!  "tools":[{"functionDeclarations":[{"name","description","parametersJsonSchema"}...]}],
//!  "generationConfig":{"temperature","topP","topK","thinkingConfig":{"includeThoughts","thinkingLevel"}}}
//! ```
//!
//! History rules reproduced from gemini-cli `geminiChat.ts`:
//! - thought parts are never replayed (`processStreamResponse` drops `part.thought`);
//! - a `thoughtSignature` stays on the part that carried it (a `Block::Reasoning` with empty text
//!   and a `sig` marks "the next part carries this signature");
//! - `ensureActiveLoopHasThoughtSignatures`: the first `functionCall` of every model turn without a
//!   signature gets [`SYNTHETIC_THOUGHT_SIGNATURE`];
//! - all tool results of one step go back as one `user` content of `functionResponse` parts,
//!   `{"output": ...}` on success and `{"error": ...}` on failure (`convertToFunctionResponse`).

use mh_core::json::Json;
use mh_core::msg::{Block, Image, Msg, Part};
use mh_core::provider::Req;

/// geminiChat.ts `SYNTHETIC_THOUGHT_SIGNATURE`.
pub const SYNTHETIC_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// `generationConfig`, from gemini-cli's `defaultModelConfigs.ts` aliases.
#[derive(Clone, Debug, PartialEq)]
pub struct GenCfg {
    pub temperature: f64,
    pub top_p: f64,
    pub top_k: Option<f64>,
    pub include_thoughts: bool,
    /// Gemini 3+: `thinkingLevel` ("LOW" | "HIGH" ...).
    pub thinking_level: Option<String>,
    /// Gemini 2.5: `thinkingBudget` (tokens; -1 dynamic).
    pub thinking_budget: Option<i64>,
}

impl GenCfg {
    /// Alias `base`: `{temperature: 0, topP: 1}` (compression and other internal requests).
    pub fn base() -> GenCfg {
        GenCfg { temperature: 0.0, top_p: 1.0, top_k: None, include_thoughts: false, thinking_level: None, thinking_budget: None }
    }

    /// Alias `chat-base-3` (`chat-base` + `thinkingLevel: HIGH`) for Gemini 3 and later, `chat-base-2.5`
    /// (`thinkingBudget: DEFAULT_THINKING_MODE` = 8192) for 2.x. gemini-cli @a637190 does not know
    /// Gemini 4 and would fall back to plain `chat-base` (no level); we treat Gemini 4 like 3.x.
    pub fn for_model(model: &str) -> GenCfg {
        let m = model.trim_start_matches("models/");
        let mut c = GenCfg { temperature: 1.0, top_p: 0.95, top_k: Some(64.0), include_thoughts: true, thinking_level: None, thinking_budget: None };
        if m.starts_with("gemini-2") {
            c.thinking_budget = Some(8192);
        } else {
            c.thinking_level = Some("HIGH".into());
        }
        c
    }

    /// Map the harness's effort ("off" | "low" | "high" | "max" | "") onto the thinking knob.
    pub fn with_effort(&self, effort: &str) -> GenCfg {
        let mut c = self.clone();
        if c.thinking_level.is_some() {
            c.thinking_level = Some(
                match effort {
                    "off" | "minimal" => "MINIMAL",
                    "low" => "LOW",
                    "medium" => "MEDIUM",
                    _ => "HIGH",
                }
                .into(),
            );
        } else if c.thinking_budget.is_some() {
            c.thinking_budget = Some(match effort {
                "off" => 0,
                "low" => 1024,
                "max" => -1,
                _ => 8192,
            });
        }
        c
    }

    pub fn to_json(&self) -> Json {
        let mut g = Json::obj().with("temperature", self.temperature).with("topP", self.top_p);
        if let Some(k) = self.top_k {
            g = g.with("topK", k);
        }
        if self.include_thoughts || self.thinking_level.is_some() || self.thinking_budget.is_some() {
            let mut t = Json::obj();
            if self.include_thoughts {
                t = t.with("includeThoughts", true);
            }
            if let Some(b) = self.thinking_budget {
                t = t.with("thinkingBudget", Json::Num(b as f64));
            }
            if let Some(l) = &self.thinking_level {
                t = t.with("thinkingLevel", l.as_str());
            }
            g = g.with("thinkingConfig", t);
        }
        g
    }
}

fn text_part(t: &str) -> Json {
    Json::obj().with("text", t)
}

fn image_part(im: &Image) -> Json {
    Json::obj().with("inlineData", Json::obj().with("data", im.data.as_str()).with("mimeType", im.media_type.as_str()))
}

fn args_json(raw: &str) -> Json {
    match Json::parse(raw) {
        Ok(j @ Json::Obj(_)) => j,
        _ => Json::obj(),
    }
}

fn model_parts(blocks: &[Block]) -> Vec<Json> {
    let mut parts = Vec::new();
    let mut sig: Option<&str> = None;
    for b in blocks {
        let mut p = match b {
            Block::Reasoning { text, sig: s } => {
                // Thought text is not replayed; a bare signature belongs to the next part.
                if text.is_empty() {
                    sig = s.as_deref().or(sig);
                }
                continue;
            }
            Block::Text(t) => {
                if t.is_empty() {
                    continue;
                }
                text_part(t)
            }
            Block::ToolCall { id, name, args } => Json::obj().with("functionCall", Json::obj().with("id", id.as_str()).with("args", args_json(args)).with("name", name.as_str())),
        };
        if let Some(s) = sig.take() {
            p.set("thoughtSignature", s);
        }
        parts.push(p);
    }
    // ensureActiveLoopHasThoughtSignatures: only the first functionCall of the turn matters.
    if let Some(p) = parts.iter_mut().find(|p| p.get("functionCall").is_some()) {
        if p.get("thoughtSignature").is_none() {
            p.set("thoughtSignature", SYNTHETIC_THOUGHT_SIGNATURE);
        }
    }
    parts
}

fn content(parts: Vec<Json>, role: &str) -> Json {
    Json::obj().with("parts", Json::Arr(parts)).with("role", role)
}

/// `contents` for a history.
pub fn contents(messages: &[Msg]) -> Vec<Json> {
    let mut out: Vec<Json> = Vec::new();
    // tool call id -> name, from the model turns seen so far
    let mut names: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        match &messages[i] {
            Msg::User(texts) => out.push(content(texts.iter().map(|t| text_part(t)).collect(), "user")),
            Msg::UserParts(ps) => out.push(content(
                ps.iter()
                    .map(|p| match p {
                        Part::Text(t) => text_part(t),
                        Part::Image(im) => image_part(im),
                    })
                    .collect(),
                "user",
            )),
            Msg::System(s) => out.push(content(vec![text_part(s)], "user")),
            Msg::Assistant(blocks) => {
                for b in blocks {
                    if let Block::ToolCall { id, name, .. } = b {
                        names.push((id.clone(), name.clone()));
                    }
                }
                let parts = model_parts(blocks);
                if !parts.is_empty() {
                    out.push(content(parts, "model"));
                }
            }
            Msg::Tool { .. } => {
                let mut parts = Vec::new();
                while let Some(Msg::Tool { id, content: text, is_error, parts: tp }) = messages.get(i) {
                    let name = names.iter().rev().find(|n| &n.0 == id).map(|n| n.1.as_str()).unwrap_or("generic_tool");
                    let resp = if *is_error { Json::obj().with("error", text.as_str()) } else { Json::obj().with("output", text.as_str()) };
                    let mut fr = Json::obj().with("id", id.as_str()).with("name", name).with("response", resp);
                    // Multimodal function responses (Gemini 3+): binary content rides inside the
                    // functionResponse (`convertToFunctionResponse`), the output says how many items.
                    let imgs: Vec<Json> = tp.iter().filter_map(|p| if let Part::Image(im) = p { Some(image_part(im)) } else { None }).collect();
                    if !imgs.is_empty() {
                        fr = fr.with("parts", Json::Arr(imgs));
                    }
                    parts.push(Json::obj().with("functionResponse", fr));
                    i += 1;
                }
                out.push(content(parts, "user"));
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The full request body.
pub fn body(r: &Req, cfg: &GenCfg) -> Json {
    let mut b = Json::obj().with("contents", Json::Arr(contents(r.messages)));
    if !r.system.is_empty() {
        b = b.with("systemInstruction", content(vec![text_part(r.system)], "user"));
    }
    if !r.tools.is_empty() {
        let decls: Vec<Json> = r.tools.iter().map(|t| Json::obj().with("name", t.name.as_str()).with("description", t.description.as_str()).with("parametersJsonSchema", t.schema.clone())).collect();
        b = b.with("tools", Json::Arr(vec![Json::obj().with("functionDeclarations", Json::Arr(decls))]));
    }
    b.with("generationConfig", cfg.to_json())
}
