//! `streamGenerateContent?alt=sse` parsing.
//!
//! Each SSE event is `data: <GenerateContentResponse JSON>`. Per chunk, `candidates[0].content.parts`
//! carry `text` (answer), `text` + `thought: true` (reasoning summary), `functionCall` (complete
//! name + args; the API does not split one call over chunks unless asked to), and `thoughtSignature`
//! on any of them. `finishReason`, `usageMetadata` and `promptFeedback.blockReason` arrive on the
//! last chunks.
//!
//! What becomes history follows gemini-cli `processStreamResponse` (geminiChat.ts): thought parts are
//! dropped (they surface as `Block::Reasoning` for display only, their signature discarded), empty
//! text parts are dropped (and with them their signature), consecutive text parts merge (the
//! first part's signature is kept), and a signature on a kept part is recorded as an empty
//! `Block::Reasoning { sig }` right before that part's block.
//!
//! Validation (gemini-cli `InvalidStreamError`, retried by the caller): without a function call,
//! the stream fails if it has no finish reason, finished with `MALFORMED_FUNCTION_CALL` /
//! `UNEXPECTED_TOOL_CALL`, or produced no visible text.

use mh_core::json::Json;
use mh_core::msg::{Block, Reply, Stop, Usage};
use mh_core::provider::Ev;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, PartialEq)]
pub enum Fail {
    Aborted,
    /// Retry the same request (broken stream, API error event, invalid content).
    Retry(String),
    /// Give up (blocked prompt and the like).
    Fatal(String),
}

/// Calls `f(data)` for each SSE event's data (multi-line data joined with '\n').
pub fn sse<R: Read>(r: R, abort: &AtomicBool, mut f: impl FnMut(&str) -> Result<(), Fail>) -> Result<(), Fail> {
    let mut br = BufReader::new(r);
    let mut data = String::new();
    let mut line = String::new();
    loop {
        if abort.load(Ordering::Relaxed) {
            return Err(Fail::Aborted);
        }
        line.clear();
        let n = br.read_line(&mut line).map_err(|e| Fail::Retry(format!("stream read failed: {}", e)))?;
        let l = line.trim_end_matches(['\r', '\n']);
        if n == 0 || l.is_empty() {
            if !data.is_empty() {
                f(&data)?;
                data.clear();
            }
            if n == 0 {
                return Ok(());
            }
            continue;
        }
        if let Some(d) = l.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        // `event:`, `id:`, comments: ignored
    }
}

/// Accumulates one response.
#[derive(Default)]
pub struct Acc {
    pub blocks: Vec<Block>,
    pub finish: Option<String>,
    pub finish_message: Option<String>,
    pub block_reason: Option<String>,
    pub usage: Usage,
    pub has_call: bool,
    pub has_thought: bool,
    calls: u32,
    /// Whether the last block is a text run still open for merging.
    text_open: bool,
    thought_open: bool,
    /// `{name}_{ms}_` prefix stem for synthesized call ids (gemini-cli turn.ts).
    stamp: u64,
    /// A signature on an empty text part goes to the text run before it (agy keeps it on the
    /// answer's text part) instead of being dropped with the part (gemini-cli).
    pub keep_empty_sig: bool,
}

impl Acc {
    pub fn new() -> Acc {
        Acc::with_stamp(mh_core::util::now_ms())
    }

    /// `stamp`: the `Date.now()` part of synthesized call ids (tests pin it).
    pub fn with_stamp(stamp: u64) -> Acc {
        Acc { stamp, ..Acc::default() }
    }

    /// Feed one chunk (supports both public Gemini top-level `GenerateContentResponse`
    /// and Cloud Code's `{"response": <GenerateContentResponse>, "traceId": ...}` envelope).
    pub fn chunk(&mut self, j: &Json, on: &mut dyn FnMut(Ev)) -> Result<(), Fail> {
        if let Some(e) = j.get("error") {
            let msg = e.str("message").unwrap_or("unknown error");
            let code = e.num("code").map(|c| c as i64).unwrap_or(0);
            return Err(Fail::Retry(format!("Gemini stream error {}: {}", code, msg)));
        }
        let j = match j.get("response") {
            Some(r @ Json::Obj(_)) => r,
            _ => j,
        };
        if let Some(e) = j.get("error") {
            let msg = e.str("message").unwrap_or("unknown error");
            let code = e.num("code").map(|c| c as i64).unwrap_or(0);
            return Err(Fail::Retry(format!("Gemini stream error {}: {}", code, msg)));
        }
        if let Some(pf) = j.get("promptFeedback") {
            if let Some(b) = pf.str("blockReason") {
                self.block_reason = Some(b.to_string());
            }
        }
        if let Some(u) = j.get("usageMetadata") {
            let n = |k: &str| u.num(k).unwrap_or(0.0) as u64;
            self.usage = Usage { prompt: n("promptTokenCount"), cache_hit: n("cachedContentTokenCount"), output: n("candidatesTokenCount") + n("thoughtsTokenCount") };
        }
        let cands = match j.get("candidates").and_then(|c| c.as_arr()) {
            Some(c) => c,
            None => return Ok(()),
        };
        if let Some(fr) = cands.iter().find_map(|c| c.str("finishReason")) {
            self.finish = Some(fr.to_string());
            if let Some(m) = cands.iter().find_map(|c| c.str("finishMessage")) {
                self.finish_message = Some(m.to_string());
            }
        }
        let parts = match cands.first().and_then(|c| c.get("content")).and_then(|c| c.get("parts")).and_then(|p| p.as_arr()) {
            Some(p) => p,
            None => return Ok(()),
        };
        for p in parts {
            let sig = p.str("thoughtSignature").filter(|s| !s.is_empty());
            if p.get("thought").and_then(|t| t.as_bool()) == Some(true) {
                self.has_thought = true;
                let t = p.str("text").unwrap_or("");
                if t.is_empty() {
                    continue;
                }
                on(Ev::Reasoning(t));
                match self.blocks.last_mut() {
                    Some(Block::Reasoning { text, .. }) if self.thought_open => text.push_str(t),
                    _ => self.blocks.push(Block::Reasoning { text: t.to_string(), sig: None }),
                }
                self.thought_open = true;
                self.text_open = false;
                continue;
            }
            if let Some(fc) = p.get("functionCall") {
                self.has_call = true;
                let name = fc.str("name").map(|n| n.trim()).filter(|n| !n.is_empty()).unwrap_or("generic_tool").to_string();
                let id = match fc.str("id").filter(|s| !s.is_empty()) {
                    Some(id) => id.to_string(),
                    None => format!("{}_{}_{}", name, self.stamp, self.calls),
                };
                self.calls += 1;
                let args = match fc.get("args") {
                    Some(a @ Json::Obj(_)) => a.to_string(),
                    _ => "{}".to_string(),
                };
                if let Some(s) = sig {
                    self.blocks.push(Block::Reasoning { text: String::new(), sig: Some(s.to_string()) });
                }
                on(Ev::ToolStart { id: &id, name: &name });
                on(Ev::ToolArgs(&args));
                self.blocks.push(Block::ToolCall { id, name, args });
                self.text_open = false;
                self.thought_open = false;
                continue;
            }
            if let Some(t) = p.str("text") {
                if t.is_empty() {
                    if let (true, Some(sg), Some(Block::Text(_))) = (self.keep_empty_sig, sig, self.blocks.last()) {
                        let at = self.blocks.len() - 1;
                        if !matches!(at.checked_sub(1).map(|i| &self.blocks[i]), Some(Block::Reasoning { text, .. }) if text.is_empty()) {
                            self.blocks.insert(at, Block::Reasoning { text: String::new(), sig: Some(sg.to_string()) });
                        }
                    }
                    continue; // isEmptyTextPart: dropped, signature too
                }
                on(Ev::Text(t));
                if self.text_open {
                    if let Some(Block::Text(s)) = self.blocks.last_mut() {
                        s.push_str(t);
                        continue;
                    }
                }
                if let Some(s) = sig {
                    self.blocks.push(Block::Reasoning { text: String::new(), sig: Some(s.to_string()) });
                }
                self.blocks.push(Block::Text(t.to_string()));
                self.text_open = true;
                self.thought_open = false;
            }
            // inlineData / executableCode / codeExecutionResult from the model: not used by this harness.
        }
        Ok(())
    }

    /// Visible answer text (gemini-cli strips zero-width characters and HTML comments first).
    pub fn visible_text(&self) -> String {
        let mut s: String = self.blocks.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.as_str()) } else { None }).collect();
        s.retain(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}' | '\u{200E}' | '\u{200F}'));
        while let Some(a) = s.find("<!--") {
            match s[a..].find("-->") {
                Some(b) => s.replace_range(a..a + b + 3, ""),
                None => break,
            }
        }
        s.trim().to_string()
    }

    /// gemini-cli's stream validation; `Ok` is the reply.
    pub fn finish(self) -> Result<Reply, Fail> {
        // gemini-cli has no blockReason branch: a blocked prompt (no candidates) is a stream without
        // a finish reason and is retried like one; we keep the reason in the message.
        if let Some(b) = &self.block_reason {
            if self.blocks.is_empty() && self.finish.is_none() {
                return Err(Fail::Retry(format!("Model stream ended without a finish reason. (NO_FINISH_REASON, blockReason: {})", b)));
            }
        }
        let fr = self.finish.as_deref();
        if !self.has_call {
            let invalid = |t: &str, m: &str| Err(Fail::Retry(format!("{} ({})", m, t)));
            match fr {
                None => return invalid("NO_FINISH_REASON", "Model stream ended without a finish reason."),
                Some("MALFORMED_FUNCTION_CALL") => return invalid("MALFORMED_FUNCTION_CALL", "Model stream ended with malformed function call."),
                Some("UNEXPECTED_TOOL_CALL") => return invalid("UNEXPECTED_TOOL_CALL", "Model stream ended with unexpected tool call."),
                _ => {}
            }
            if self.visible_text().is_empty() {
                return match fr {
                    Some("MAX_TOKENS") => invalid("MAX_TOKENS_EXCEEDED", "Model stream ended due to token limit exhaustion (MAX_TOKENS) with empty response text."),
                    Some("SAFETY") => invalid("SAFETY_BLOCKED", "Model stream ended due to safety settings (SAFETY) with empty response text."),
                    Some("RECITATION") => invalid("RECITATION_BLOCKED", "Model stream ended due to recitation settings (RECITATION) with empty response text."),
                    Some("OTHER") => invalid("OTHER_BLOCKED", "Model stream ended due to other settings (OTHER) with empty response text."),
                    _ if self.has_thought => invalid("THINKING_ONLY_RESPONSE", "Model stream ended with empty response text but contained reasoning thoughts."),
                    _ => invalid("NO_RESPONSE_TEXT", "Model stream ended with empty response text."),
                };
            }
        }
        let stop = if self.has_call {
            Stop::ToolUse
        } else if fr == Some("MAX_TOKENS") {
            Stop::MaxTokens
        } else {
            Stop::End
        };
        Ok(Reply { blocks: self.blocks, stop, usage: self.usage })
    }
}

/// Read one SSE response to the end and validate it.
pub fn translate<R: Read>(r: R, abort: &AtomicBool, on: &mut dyn FnMut(Ev)) -> Result<Reply, Fail> {
    translate_opts(r, abort, on, false)
}

/// [`translate`]; `keep_empty_sig`: see [`Acc::keep_empty_sig`].
pub fn translate_opts<R: Read>(r: R, abort: &AtomicBool, on: &mut dyn FnMut(Ev), keep_empty_sig: bool) -> Result<Reply, Fail> {
    let mut acc = Acc::new();
    acc.keep_empty_sig = keep_empty_sig;
    sse(r, abort, |d| {
        let j = Json::parse(d).map_err(|e| Fail::Retry(format!("bad stream chunk: {}", e)))?;
        acc.chunk(&j, on)
    })?;
    acc.finish()
}
