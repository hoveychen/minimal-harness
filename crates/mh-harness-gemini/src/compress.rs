//! Chat compression: gemini-cli `ChatCompressionService.compress` (context/chatCompressionService.ts)
//! with `tryCompressChat` (client.ts), non-forced path.
//!
//! - Trigger: the last request's prompt tokens >= 0.5 x the model's token limit.
//! - Split point (`findCompressSplitPoint`, preserve 30 %): weights are the JSON lengths of the wire
//!   contents; only a user content that is not function responses can start the kept part.
//! - Two summarizer requests (snapshot, then "critically evaluate" probe) with gemini-cli's
//!   compression system prompt and no tools; the final snapshot is the probe's text, else the first.
//! - New history: `[user(session_context, snapshot), model("Got it. ..."), ...kept]` — gemini-cli
//!   rebuilds it through `startChat`, which puts a fresh session context first (both user contents
//!   are merged into one when sent).
//!
//! Differences (UPSTREAM.md): no `truncateHistoryToBudget` (50k-token function-response budget) and
//! no tool-output masking; the summarizer requests stream on the session's model instead of
//! `generateContent` on a `chat-compression-*` alias; the inflation check uses gemini-cli's local
//! estimate (ASCII 1/4, other chars 1.5 tokens per char) since there is no countTokens call.

use crate::agent::Agent;
use crate::{context, prompt};
use mh_core::msg::{Block, Msg};
use mh_core::provider::{Purpose, Req};
use mh_provider_gemini::wire;
use std::sync::atomic::AtomicBool;

pub const COMPRESSION_PROMPT: &str = include_str!("upstream/compression.md");
/// `DEFAULT_COMPRESSION_TOKEN_THRESHOLD`
pub const THRESHOLD: f64 = 0.5;
/// `COMPRESSION_PRESERVE_THRESHOLD`
pub const PRESERVE: f64 = 0.3;

const ANCHOR_PREVIOUS: &str = "A previous <state_snapshot> exists in the history. You MUST integrate all still-relevant information from that snapshot into the new one, updating it with the more recent events. Do not lose established constraints or critical knowledge.";
const ANCHOR_NEW: &str = "Generate a new <state_snapshot> based on the provided history.";
const SCRATCHPAD: &str = "\n\nFirst, reason in your scratchpad. Then, generate the updated <state_snapshot>.";
const VERIFY: &str = "Critically evaluate the <state_snapshot> you just generated. Did you omit any specific technical details, file paths, tool results, or user constraints mentioned in the history? If anything is missing or could be more precise, generate a FINAL, improved <state_snapshot>. Otherwise, repeat the exact same <state_snapshot> again.";
pub const ACK: &str = "Got it. Thanks for the additional context!";

pub fn should_compress(last_prompt_tokens: u64, window: u64) -> bool {
    last_prompt_tokens > 0 && last_prompt_tokens as f64 >= THRESHOLD * window as f64
}

pub struct Info {
    pub original_tokens: u64,
    pub new_tokens: u64,
    /// Messages folded into the snapshot.
    pub dropped: usize,
}

/// One wire content: the history range it comes from, its weight, whether it may start the kept part.
struct Group {
    start: usize,
    weight: usize,
    candidate: bool,
}

fn groups(h: &[Msg]) -> Vec<Group> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < h.len() {
        let start = i;
        match &h[i] {
            Msg::Tool { .. } => {
                while matches!(h.get(i), Some(Msg::Tool { .. })) {
                    i += 1;
                }
                // Render with the model turn before it so the function names resolve.
                let from = h[..start].iter().rposition(|m| matches!(m, Msg::Assistant(_))).unwrap_or(start);
                let w = wire::contents(&h[from..i]).last().map(|c| c.to_string().len()).unwrap_or(0);
                out.push(Group { start, weight: w, candidate: false });
            }
            m => {
                i += 1;
                let w = wire::contents(std::slice::from_ref(m)).first().map(|c| c.to_string().len()).unwrap_or(0);
                if w > 0 {
                    out.push(Group { start, weight: w, candidate: !matches!(m, Msg::Assistant(_)) });
                }
            }
        }
    }
    out
}

/// `findCompressSplitPoint(contents, 1 - PRESERVE)`, as a history index.
pub fn split_point(h: &[Msg]) -> usize {
    let gs = groups(h);
    let total: usize = gs.iter().map(|g| g.weight).sum();
    let target = total as f64 * (1.0 - PRESERVE);
    let mut cum = 0usize;
    let mut last = 0usize;
    for g in &gs {
        if g.candidate {
            if cum as f64 >= target {
                return g.start;
            }
            last = g.start;
        }
        cum += g.weight;
    }
    match h.last() {
        Some(Msg::Assistant(bs)) if !bs.iter().any(|b| matches!(b, Block::ToolCall { .. })) => h.len(),
        _ => last,
    }
}

fn texts(m: &Msg) -> Vec<&str> {
    match m {
        Msg::User(ts) => ts.iter().map(|s| s.as_str()).collect(),
        Msg::UserParts(ps) => ps.iter().filter_map(|p| if let mh_core::msg::Part::Text(t) = p { Some(t.as_str()) } else { None }).collect(),
        Msg::System(s) => vec![s.as_str()],
        Msg::Assistant(bs) => bs.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.as_str()) } else { None }).collect(),
        Msg::Tool { content, .. } => vec![content.as_str()],
    }
}

/// gemini-cli `estimateTokenCountSync` for text: ASCII 0.25, anything else 1.5 tokens per char.
pub fn estimate_text(s: &str) -> f64 {
    s.chars().map(|c| if (c as u32) <= 127 { 0.25 } else { 1.5 }).sum()
}

/// Local estimate of a history's tokens (text parts by character class, everything else JSON/4).
pub fn estimate(h: &[Msg]) -> u64 {
    let mut t = 0.0;
    for c in wire::contents(h) {
        if let Some(ps) = c.get("parts").and_then(|p| p.as_arr()) {
            for p in ps {
                match p.get("text").and_then(|x| x.as_str()) {
                    Some(s) => t += estimate_text(s),
                    None => t += p.to_string().len() as f64 / 4.0,
                }
            }
        }
    }
    t.floor() as u64
}

fn reply_text(blocks: &[Block]) -> String {
    blocks.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.as_str()) } else { None }).collect()
}

/// Compress `a.history` in place. `Ok(None)`: nothing to do (no split point, empty summary, or the
/// result would not be smaller — the history is left as it was).
pub fn compress(a: &mut Agent, abort: &AtomicBool) -> Result<Option<Info>, String> {
    if a.history.is_empty() || a.compress_failed {
        return Ok(None);
    }
    let original = a.last_prompt_tokens;
    let split = split_point(&a.history);
    if split == 0 {
        return Ok(None);
    }
    let old = &a.history[..split];
    let anchor = if old.iter().any(|m| texts(m).iter().any(|t| t.contains("<state_snapshot>"))) { ANCHOR_PREVIOUS } else { ANCHOR_NEW };
    let mut msgs: Vec<Msg> = old.to_vec();
    msgs.push(Msg::User(vec![format!("{}{}", anchor, SCRATCHPAD)]));
    let ask = |msgs: &[Msg]| -> Result<String, String> {
        let r = Req { system: COMPRESSION_PROMPT, messages: msgs, tools: &[], max_tokens: 0, effort: &a.cfg.effort, session: &a.session, purpose: Purpose::Compaction, abort };
        Ok(reply_text(&a.llm.stream(&r, &mut |_| {})?.blocks))
    };
    let summary = ask(&msgs)?;
    msgs.pop();
    msgs.push(Msg::Assistant(vec![Block::Text(summary.clone())]));
    msgs.push(Msg::User(vec![VERIFY.to_string()]));
    let verified = ask(&msgs)?;
    let v = verified.trim();
    let fin = if v.is_empty() { summary.trim() } else { v }.to_string();
    if fin.is_empty() {
        return Ok(None);
    }
    let mut new_history = vec![Msg::User(vec![context::session_context(&a.cfg.workdir, &a.cfg.gemini_home), fin]), Msg::Assistant(vec![Block::Text(ACK.into())])];
    new_history.extend(a.history[split..].iter().cloned());
    let new_tokens = estimate(&new_history);
    if original > 0 && new_tokens > original {
        a.compress_failed = true;
        return Ok(None);
    }
    a.history = new_history;
    a.system = prompt::system_prompt(&prompt::Env::detect(&a.cfg.workdir, &a.cfg.gemini_home));
    Ok(Some(Info { original_tokens: original, new_tokens, dropped: split }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> Msg {
        Msg::Assistant(vec![Block::ToolCall { id: id.into(), name: "read_file".into(), args: "{}".into() }])
    }
    fn res(id: &str, s: &str) -> Msg {
        Msg::Tool { id: id.into(), content: s.into(), is_error: false, parts: vec![] }
    }

    #[test]
    fn split_only_at_plain_user_messages() {
        // A single prompt followed by tool rounds can't be split (gemini-cli's NOOP case).
        let big = "x".repeat(1000);
        let h = vec![Msg::User(vec!["ctx".into(), "prompt".into()]), call("a"), res("a", &big), call("b"), res("b", &big)];
        assert_eq!(split_point(&h), 0);
        // A later plain user message after >= 70 % of the weight is the split point.
        let mut h2 = h.clone();
        h2.push(Msg::Assistant(vec![Block::Text("done".into())]));
        h2.push(Msg::User(vec!["next".into()]));
        assert_eq!(split_point(&h2), 6);
        // Ending on a final model text: everything can go.
        let mut h3 = h.clone();
        h3.push(Msg::Assistant(vec![Block::Text("done".into())]));
        assert_eq!(split_point(&h3), h3.len());
    }

    #[test]
    fn threshold() {
        assert!(!should_compress(0, 100));
        assert!(!should_compress(49, 100));
        assert!(should_compress(50, 100));
    }

    #[test]
    fn estimates() {
        assert_eq!(estimate_text("abcd"), 1.0);
        assert_eq!(estimate_text("中"), 1.5);
    }
}
