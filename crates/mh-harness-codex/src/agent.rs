//! The sampling loop (codex `core/src/session/turn.rs::run_turn`, code mode) and inline
//! auto-compaction (`core/src/compact.rs`).
//!
//! History is the list of Responses items codex records. A new thread starts with its initial
//! context: the `additional_tools` item (the code mode tools), the base instructions and the
//! `<permissions instructions>` as developer messages, then one user message with the AGENTS.md
//! fragment and `<environment_context>`. A step streams one response, records its output items,
//! runs the tool calls in order, appends their outputs and then the `notify` items the scripts
//! produced; a step without calls or notifications ends the turn.

use crate::code_mode::CodeMode;
use crate::exec::{self, Exec, TruncationPolicy};
use crate::prompt::{self, Model};
use crate::tools;
use crate::wire::{self, Backend, Fail, Params};
use mh_core::json::Json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Efforts accepted (codex `ReasoningEffort`) plus mh's `off` / `max`.
pub const EFFORTS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "off", "max"];

/// codex `stream_max_retries`.
pub const STREAM_MAX_RETRIES: u32 = 5;
/// `COMPACT_USER_MESSAGE_MAX_TOKENS`.
pub const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000;

#[derive(Clone)]
pub struct Config {
    pub workdir: PathBuf,
    pub model: String,
    /// None: the model's default.
    pub effort: Option<String>,
    /// `$CODEX_HOME` (only AGENTS.md / AGENTS.override.md are read).
    pub codex_home: PathBuf,
    /// Override the model's context window (auto-compaction at 90 %).
    pub context_window: Option<u64>,
    /// MCP servers (`mh_mcp::session`): their tools are deferred `mcp__<server>` namespaces.
    pub mcp: Arc<mh_mcp::Servers>,
}

impl Default for Config {
    fn default() -> Config {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Config { workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")), model: prompt::DEFAULT_MODEL.into(), effort: None, codex_home: home.join(".codex"), context_window: None, mcp: mh_mcp::Servers::none() }
    }
}

/// mh effort names to codex's.
pub fn effort_name(e: &str) -> Result<&'static str, String> {
    Ok(match e {
        "none" | "off" => "none",
        "minimal" => "minimal",
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" | "max" => "xhigh",
        _ => return Err(format!("effort must be one of none|minimal|low|medium|high|xhigh (or off|max), got {}", e)),
    })
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Usage {
    pub prompt: u64,
    pub cache_hit: u64,
    pub output: u64,
}

pub struct Agent {
    pub cfg: Config,
    pub model: Model,
    pub backend: Arc<dyn Backend>,
    /// Thread id (uuid v7): `prompt_cache_key`.
    pub thread: String,
    pub history: Vec<Json>,
    pub exec: Arc<Exec>,
    pub code_mode: Arc<CodeMode>,
    pub totals: Usage,
    /// Total tokens (input + output) of the last response: the auto-compaction trigger.
    pub last_total: u64,
}

const CONTEXT_PREFIXES: [&str; 6] = ["# AGENTS.md instructions", "<environment_context>", "<user_instructions>", "<skill>", "<user_shell_command>", "<turn_aborted>"];

fn first_text(it: &Json) -> Option<&str> {
    it.get("content")?.as_arr()?.iter().find_map(|c| c.str("text"))
}

/// A user message that is not a contextual fragment (`parse_turn_item` -> UserMessage).
fn is_user_message(it: &Json) -> bool {
    it.str("type") == Some("message") && it.str("role") == Some("user") && !first_text(it).map(|t| CONTEXT_PREFIXES.iter().any(|p| t.starts_with(p))).unwrap_or(false)
}

fn is_summary(it: &Json) -> bool {
    first_text(it).map(|t| t.starts_with(&format!("{}\n", prompt::SUMMARY_PREFIX))).unwrap_or(false)
}

fn user_text(it: &Json) -> String {
    it.get("content").and_then(|c| c.as_arr()).map(|v| v.iter().filter_map(|c| c.str("text")).collect::<Vec<_>>().join("")).unwrap_or_default()
}

impl Agent {
    pub fn new(cfg: Config, backend: Arc<dyn Backend>, thread: &str) -> Agent {
        let mut model = Model::lookup(&cfg.model);
        if let Some(w) = cfg.context_window {
            model.context_window = w;
        }
        let exec = Arc::new(Exec::new());
        let code_mode = CodeMode::new(exec.clone(), &cfg.workdir, cfg.mcp.clone());
        Agent { cfg, model, backend, thread: thread.into(), history: Vec::new(), exec, code_mode, totals: Usage::default(), last_total: 0 }
    }

    /// `build_initial_context`: the code mode tools, the base instructions, the permissions
    /// message and the contextual user message.
    pub fn initial_context(&self) -> Vec<Json> {
        let tools = Json::parse(prompt::CODE_MODE_TOOLS).unwrap_or(Json::Arr(vec![]));
        let mut out = vec![
            Json::obj().with("type", "additional_tools").with("id", crate::ids::item("at")).with("role", "developer").with("tools", tools),
            wire::message(&crate::ids::item("msg"), "developer", vec![wire::input_text(self.model.instructions)]),
        ];
        // the permissions message; with MCP tools, the deferred namespaces follow (world state `tools`)
        let mut perms = vec![wire::input_text(prompt::PERMISSIONS.trim_end_matches('\n'))];
        if let Some(f) = self.code_mode.tools_fragment() {
            perms.push(wire::input_text(f));
        }
        out.push(wire::message(&crate::ids::item("msg"), "developer", perms));
        let mut parts = Vec::new();
        if let Some(a) = prompt::agents_md(&self.cfg.workdir, &self.cfg.codex_home) {
            parts.push(wire::input_text(&a));
        }
        let (date, tz) = prompt::local_time_context();
        let shell = format!("{:?}", self.exec.shell().shell_type).to_lowercase();
        parts.push(wire::input_text(&prompt::environment_context(&self.cfg.workdir, &shell, &date, &tz)));
        out.push(wire::message(&crate::ids::item("msg"), "user", parts));
        out
    }

    fn effort(&self) -> Option<String> {
        match &self.cfg.effort {
            Some(e) => effort_name(e).ok().map(String::from),
            None => Some(self.model.default_effort.to_string()),
        }
    }

    fn body(&self, extra: &[Json]) -> Json {
        let mut input = Vec::with_capacity(self.history.len() + extra.len());
        input.extend(self.history.iter().cloned());
        input.extend(extra.iter().cloned());
        let effort = self.effort();
        let p = Params { model: &self.model.slug, effort: effort.as_deref(), verbosity: self.model.verbosity, prompt_cache_key: &self.thread, is_openai: self.backend.is_openai() };
        wire::body(&p, &input)
    }

    /// One streamed request with codex's retry policy; returns the normalized output items.
    fn sample(&mut self, body: &Json, abort: &AtomicBool, emit: &mut dyn FnMut(Json), quiet: bool) -> Result<Vec<Json>, Fail> {
        let mut attempt = 0u32;
        loop {
            let mut done: Vec<Json> = Vec::new();
            let mut cur_tool = String::new();
            let r = self.backend.stream(body, abort, &mut |e| {
                let ty = e.str("type").unwrap_or("");
                match ty {
                    "response.output_text.delta" if !quiet => emit(Json::obj().with("t", "text").with("d", e.str("delta").unwrap_or(""))),
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" if !quiet => emit(Json::obj().with("t", "reasoning").with("d", e.str("delta").unwrap_or(""))),
                    "response.output_item.added" if !quiet => {
                        if let Some(it) = e.get("item") {
                            if matches!(it.str("type"), Some("function_call") | Some("custom_tool_call")) {
                                cur_tool = it.str("call_id").unwrap_or("").to_string();
                                emit(Json::obj().with("t", "tool_start").with("id", cur_tool.as_str()).with("name", it.str("name").unwrap_or("")));
                            }
                        }
                    }
                    "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" if !quiet => emit(Json::obj().with("t", "tool_args").with("id", cur_tool.as_str()).with("d", e.str("delta").unwrap_or(""))),
                    "response.output_item.done" => {
                        if let Some(it) = e.get("item") {
                            done.push(it.clone());
                        }
                    }
                    _ => {}
                }
            });
            match r {
                Ok(resp) => {
                    if let Some(u) = resp.get("usage") {
                        let n = |o: Option<&Json>, k: &str| o.and_then(|o| o.num(k)).unwrap_or(0.0) as u64;
                        let (inp, out) = (n(Some(u), "input_tokens"), n(Some(u), "output_tokens"));
                        let cached = n(u.get("input_tokens_details"), "cached_tokens");
                        let total = u.num("total_tokens").map(|t| t as u64).unwrap_or(inp + out);
                        self.totals.prompt += inp;
                        self.totals.cache_hit += cached;
                        self.totals.output += out;
                        self.last_total = total;
                        emit(Json::obj().with("t", "usage").with("prompt", inp).with("cache_hit", cached).with("output", out));
                    }
                    if done.is_empty() {
                        done = resp.get("output").and_then(|o| o.as_arr()).cloned().unwrap_or_default();
                    }
                    return Ok(done.iter().filter_map(wire::normalize).collect());
                }
                Err(f) => {
                    if f.aborted || abort.load(Ordering::Relaxed) {
                        return Err(Fail { aborted: true, ..f });
                    }
                    if !f.retry || attempt >= STREAM_MAX_RETRIES {
                        return Err(f);
                    }
                    attempt += 1;
                    // backoff(attempt): 200ms * 2^(attempt-1) * jitter[0.9, 1.1)
                    let jitter = 0.9 + (mh_core::util::rand64() % 2000) as f64 / 10_000.0;
                    let delay = (200.0 * 2f64.powi(attempt as i32 - 1) * jitter) as u64;
                    emit(Json::obj().with("t", "retry").with("attempt", attempt as u64).with("max", STREAM_MAX_RETRIES as u64).with("delay_ms", delay).with("reason", f.msg.as_str()));
                    if !mh_core::util::sleep_unless_aborted(delay, abort) {
                        return Err(Fail { aborted: true, ..f });
                    }
                }
            }
        }
    }

    /// One user turn: `content` is the user message's content items.
    pub fn turn(&mut self, content: Vec<Json>, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        self.code_mode.set_active(true);
        let r = self.run_turn(content, abort, emit);
        self.code_mode.set_active(false);
        if abort.load(Ordering::Relaxed) {
            self.code_mode.terminate_all();
        }
        r
    }

    fn run_turn(&mut self, content: Vec<Json>, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        if self.history.is_empty() {
            let ctx = self.initial_context();
            self.history.extend(ctx);
        }
        // pre-turn auto-compaction (`run_pre_sampling_compact`)
        self.maybe_compact(abort, emit)?;
        self.history.push(wire::message(&crate::ids::item("msg"), "user", content));
        loop {
            if abort.load(Ordering::Relaxed) {
                return Err(mh_core::msg::ABORTED.into());
            }
            let body = self.body(&[]);
            let items = self.sample(&body, abort, emit, false).map_err(|f| if f.aborted { mh_core::msg::ABORTED.to_string() } else { f.msg })?;
            let calls: Vec<tools::Call> = items.iter().filter_map(tools::Call::from_item).collect();
            self.history.extend(items);
            // parallel_tool_calls is off: calls run in order
            for c in &calls {
                emit(Json::obj().with("t", "tool_call").with("id", c.call_id.as_str()).with("name", c.name.as_str()).with("args", c.payload.as_str()));
                let out = if abort.load(Ordering::Relaxed) {
                    crate::code_mode::Out::text("aborted by user".into(), true)
                } else {
                    tools::run(&self.code_mode, c, abort, &mut |m| emit(Json::obj().with("t", "notice").with("text", m)))
                };
                emit(Json::obj().with("t", "tool_result").with("id", c.call_id.as_str()).with("content", out.text.as_str()).with("is_error", out.is_error));
                self.history.push(wire::tool_output(c.custom, &c.call_id, out.output));
            }
            // `notify` output is pending input: recorded after the step, and it asks for a follow-up
            let notes = self.code_mode.take_notifies();
            if calls.is_empty() && notes.is_empty() {
                return Ok(());
            }
            self.history.extend(notes);
            // mid-turn auto-compaction when the limit is reached and the model wants a follow-up
            self.maybe_compact(abort, emit)?;
        }
    }

    fn maybe_compact(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        if self.last_total < self.model.auto_compact_limit() || self.history.is_empty() {
            return Ok(());
        }
        self.compact(abort, emit)
    }

    /// Inline compaction (`run_inline_auto_compact_task`): ask for a summary, rebuild the history.
    pub fn compact(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        let before = self.last_total;
        // the compaction prompt carries no id
        let prompt_msg = Json::obj().with("type", "message").with("role", "user").with("content", Json::Arr(vec![wire::input_text(prompt::SUMMARIZATION_PROMPT)]));
        let mut dropped = 0usize;
        let items = loop {
            let body = self.body(std::slice::from_ref(&prompt_msg));
            match self.sample(&body, abort, emit, true) {
                Ok(items) => break items,
                Err(f) if f.too_long && self.history.len() > 1 => {
                    // `history.remove_first_item()` and retry
                    self.history.remove(0);
                    dropped += 1;
                }
                Err(f) => return Err(if f.aborted { mh_core::msg::ABORTED.into() } else { format!("Error running local compact task: {}", f.msg) }),
            }
        };
        let summary = items.iter().rev().find(|i| i.str("role") == Some("assistant")).and_then(wire::message_text).unwrap_or_default();
        let old = self.history.len() + dropped;
        let new = build_compacted_history(&self.history, &summary, self.initial_context());
        self.history = new;
        self.last_total = 0;
        emit(Json::obj().with("t", "compaction").with("shadowed", old.saturating_sub(self.history.len()) as u64).with("prompt", before).with("cache_hit", 0u64));
        Ok(())
    }
}

/// `build_compacted_history` + `insert_initial_context_before_last_real_user_or_summary`.
pub fn build_compacted_history(items: &[Json], summary: &str, initial: Vec<Json>) -> Vec<Json> {
    let users: Vec<&Json> = items.iter().filter(|i| is_user_message(i) && !is_summary(i)).collect();
    let mut kept: Vec<Json> = Vec::new();
    let mut remaining = COMPACT_USER_MESSAGE_MAX_TOKENS;
    for u in users.iter().rev() {
        if remaining == 0 {
            break;
        }
        let text = user_text(u);
        let tokens = exec::approx_token_count(&text);
        let only_text = u.get("content").and_then(|c| c.as_arr()).map(|v| v.iter().all(|c| c.str("type") == Some("input_text"))).unwrap_or(true);
        let mut m = Json::obj().with("type", "message");
        if let Some(id) = u.get("id") {
            m.set("id", id.clone());
        }
        m.set("role", "user");
        if tokens <= remaining && only_text {
            m.set("content", u.get("content").cloned().unwrap_or(Json::Arr(vec![])));
        } else {
            m.set("content", Json::Arr(vec![wire::input_text(&exec::truncate_text(&text, TruncationPolicy::Tokens(remaining)))]));
        }
        kept.push(m);
        remaining = remaining.saturating_sub(tokens);
    }
    kept.reverse();
    let summary = if summary.is_empty() { "(no summary available)" } else { summary };
    let has_real = !kept.is_empty();
    kept.push(wire::message(&crate::ids::item("msg"), "user", vec![wire::input_text(&format!("{}\n{}", prompt::SUMMARY_PREFIX, summary))]));
    let at = if has_real { kept.len() - 2 } else { kept.len() - 1 };
    kept.splice(at..at, initial);
    kept
}

/// Export: `{thread, items}`.
pub fn history_to_json(a: &Agent) -> Json {
    Json::obj().with("thread", a.thread.as_str()).with("items", Json::Arr(a.history.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(t: &str) -> Json {
        wire::message("msg_u", "user", vec![wire::input_text(t)])
    }

    #[test]
    fn compacted_layout() {
        let items = vec![wire::message("p", "developer", vec![wire::input_text("<permissions instructions>")]), user("<environment_context>x</environment_context>"), user("first"), Json::obj().with("type", "reasoning"), user("second")];
        let init = vec![wire::message("p2", "developer", vec![wire::input_text("perm")])];
        let h = build_compacted_history(&items, "sum", init.clone());
        let texts: Vec<String> = h.iter().map(user_text).collect();
        assert_eq!(texts, ["first", "perm", "second", &format!("{}\nsum", prompt::SUMMARY_PREFIX)]);
        // nothing real: context before the summary; a previous summary is not kept
        let h = build_compacted_history(&h[3..], "", init);
        let texts: Vec<String> = h.iter().map(user_text).collect();
        assert_eq!(texts, ["perm".to_string(), format!("{}\n(no summary available)", prompt::SUMMARY_PREFIX)]);
    }

    #[test]
    fn efforts() {
        assert_eq!(effort_name("off").unwrap(), "none");
        assert_eq!(effort_name("max").unwrap(), "xhigh");
        assert!(effort_name("huge").is_err());
    }
}
