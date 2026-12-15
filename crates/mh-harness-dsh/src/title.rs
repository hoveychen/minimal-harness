//! Model-generated session title (dsh-session-title-first-prompt-llm 0.2.1 with dsh-base's
//! config: targetWords 5, targetCjkCharacters 10, maxInputBytes 4096, maxOutputTokens 4096,
//! timeoutMs 60000; the session-title service caps the title at 80 bytes).
//! Same model, thinking disabled, no tools; started once the root session's first human
//! message has gone out in a main request. On any failure the fallback title stays.

use mh_core::json::Json;
use mh_core::msg::{Block, Msg, Stop};
use mh_core::provider::{Provider, Purpose, Req};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

const TARGET_WORDS: u32 = 5;
const TARGET_CJK: u32 = 10;
const MAX_INPUT_BYTES: usize = 4096;
const MAX_OUTPUT_TOKENS: u64 = 4096;
const TIMEOUT: Duration = Duration::from_millis(60_000);
const MAX_TITLE_BYTES: usize = 80;
/// Session-log seq of the first human message: dsh's value for a fresh session (req02.json).
pub const FIRST_MESSAGE_SEQ: u64 = 8;

pub fn system_prompt() -> String {
    [
        "Create a concise title for an AI coding-assistant session from the supplied human messages.".to_string(),
        "Return only the title on one line, **in plain text of natural language**, with no quotes, prefix, explanation, Markdown, XML, or terminal control codes. No code is allowed.".to_string(),
        "Use the language of the messages.".to_string(),
        format!("Aim for about {} words in non-CJK languages or {} CJK characters.", TARGET_WORDS, TARGET_CJK),
        "If the messages give little to name, still return a short best-effort title, such as Greeting, instead of explaining.".to_string(),
    ]
    .join("\n")
}

pub fn frame(seq: u64, text: &str) -> String {
    let arr = Json::Arr(vec![Json::obj().with("seq", seq).with("text", text)]);
    format!("Generate the session title from this JSON array of human messages:\n{}", arr.to_string())
}

/// dsh cleanTitleText: drop terminal escape sequences and control/bidi characters, collapse
/// whitespace, trim.
pub fn clean(s: &str) -> String {
    let mut out = String::new();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '\u{1b}' {
            i += 1;
            if i < cs.len() && cs[i] == ']' {
                // OSC: until BEL or ESC \
                while i < cs.len() && cs[i] != '\u{7}' && !(cs[i] == '\u{1b}' && cs.get(i + 1) == Some(&'\\')) {
                    i += 1;
                }
                i += if i < cs.len() && cs[i] == '\u{1b}' { 2 } else { 1 };
            } else if i < cs.len() && cs[i] == '[' {
                i += 1;
                while i < cs.len() && !('@'..='~').contains(&cs[i]) {
                    i += 1;
                }
                i += 1;
            } else {
                i += 1;
            }
            continue;
        }
        let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if (c.is_control() && !c.is_whitespace()) || bidi {
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn truncate_bytes(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// dsh titleFromOutput: first non-empty line, minus `*`/`**`/`***` emphasis wrapping it whole.
pub fn from_output(text: &str) -> String {
    let line = text.split('\n').map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("");
    for n in (1..=3).rev() {
        let m = "*".repeat(n);
        if line.len() > 2 * n && line.starts_with(&m) && line.ends_with(&m) {
            let inner = &line[n..line.len() - n];
            let first_ok = !inner.starts_with(char::is_whitespace) && !inner.ends_with(char::is_whitespace);
            if first_ok && !inner.starts_with('*') && !inner.ends_with('*') {
                return if inner.contains(&m) { line.to_string() } else { inner.to_string() };
            }
        }
    }
    line.to_string()
}

/// One title request; Err keeps the fallback.
pub fn generate(llm: &dyn Provider, session: &str, first_message: &str) -> Result<String, String> {
    let input = frame(FIRST_MESSAGE_SEQ, first_message);
    if input.len() > MAX_INPUT_BYTES {
        return Err(format!("session-title-llm: input is {} bytes, exceeding maxInputBytes {}", input.len(), MAX_INPUT_BYTES));
    }
    let system = system_prompt();
    let messages = vec![Msg::User(vec![input])];
    let abort = Arc::new(AtomicBool::new(false));
    let a2 = abort.clone();
    std::thread::spawn(move || {
        std::thread::sleep(TIMEOUT);
        a2.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let req = Req { system: &system, messages: &messages, tools: &[], max_tokens: MAX_OUTPUT_TOKENS, effort: "off", session, purpose: Purpose::Aux, abort: &abort };
    let reply = llm.stream(&req, &mut |_| {})?;
    match reply.stop {
        Stop::MaxTokens => return Err("session-title-llm: title output reached maxOutputTokens".into()),
        Stop::ToolUse => return Err("session-title-llm: title output must contain text only".into()),
        _ => {}
    }
    if reply.blocks.iter().any(|b| matches!(b, Block::ToolCall { .. })) {
        return Err("session-title-llm: title output must contain text only".into());
    }
    let text: Vec<&str> = reply.blocks.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.as_str()) } else { None }).collect();
    let title = truncate_bytes(&clean(&from_output(&text.join(" "))), MAX_TITLE_BYTES).trim_end().to_string();
    if title.is_empty() {
        return Err("session-title-llm: title model produced no text".into());
    }
    Ok(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_text_matches_dsh_capture() {
        let cap = Json::parse(include_str!("../ref/dsh-capture/req02.json")).unwrap();
        let cap = cap.get("body").unwrap_or(&cap);
        assert_eq!(cap.str("system").unwrap(), system_prompt());
        let msg = cap.get("messages").unwrap().as_arr().unwrap()[0].get("content").unwrap().as_arr().unwrap()[0].str("text").unwrap().to_string();
        assert_eq!(msg, frame(8, "Fix the typo in notes.txt: change 'line two' to 'line 2'."));
    }

    #[test]
    fn output_parsing() {
        assert_eq!(from_output("\n  **Fix notes typo**  \nbecause..."), "Fix notes typo");
        assert_eq!(from_output("*a*b*"), "*a*b*");
        assert_eq!(from_output("Plain title"), "Plain title");
        assert_eq!(clean("a\u{1b}[31mb\tc\u{7}  d"), "ab c d");
        assert_eq!(truncate_bytes("修复笔记错字", 7), "修复");
    }
}
