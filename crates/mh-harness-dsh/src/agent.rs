//! Main loop, mirroring dsh's agent-loop for prompt-cache stability:
//! - fixed system prompt; all tools always declared, sorted by name (code-unit order);
//! - append-only history; the runtime-context snapshot is appended as a user message only
//!   when its text changes (never edits the system prompt);
//! - compaction (compaction-basic): threshold min(0.8·window, window−max_tokens−65536),
//!   retained tail 0.16·(window−max_tokens), tool-result pruning first, and a summarization
//!   request that replays the same system/tools/message prefix plus a final instruction;
//! - tool calls of one step: consecutive concurrency-safe calls (read, web_fetch) form a
//!   parallel pool of at most 10, any other call is a barrier run alone; results are
//!   committed in model order (dsh agent-loop tool-calls.ts);
//! - background-job completion notices are claimed as user messages before the next step's
//!   runtime context (dsh inbox `next-step`), and keep a turn going that would otherwise end.

use crate::config::Config;
use crate::json::Json;
use crate::llm::{self, Block, Ev, Msg, Part, Stop, ToolDef, Usage};
use crate::store::{Record, Store};
use crate::tools;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const SYSTEM_TEMPLATE: &str = include_str!("../assets/system.txt");
const RC_HEADER: &str = "Current runtime context. This snapshot supersedes earlier runtime-context snapshots.";
const HEADROOM: u64 = 65_536;
const THRESHOLD_RATIO: f64 = 0.8;
const RETAIN_RATIO: f64 = 0.16;
const PRUNE_THRESHOLD: usize = 8192;
const PRUNE_HEAD: usize = 4096;
const PRUNE_TAIL: usize = 1024;
const MAX_PARALLEL_TOOL_CALLS: usize = 10;
const PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";
/// dsh-llm-deepseek DEFAULT_MAX_IMAGES_PER_REQUEST / DEFAULT_IMAGE_OFFLOAD_COUNT_QUANTUM.
const MAX_IMAGES: usize = 600;
const IMAGE_COUNT_QUANTUM: usize = 20;

/// dsh-llm `offloadedImagePrefixCount`: how many of the oldest retained images (represented sizes,
/// oldest first) to offload so a request fits; whole quanta of count and bytes, 0 when it fits.
pub fn offload_count(lengths: &[u64], max_bytes: u64, byte_quantum: u64) -> usize {
    let total: u64 = lengths.iter().sum();
    let excess_count = lengths.len().saturating_sub(MAX_IMAGES);
    let excess_bytes = total.saturating_sub(max_bytes);
    if excess_count == 0 && excess_bytes == 0 {
        return 0;
    }
    let bq = byte_quantum.max(1);
    let remove_count = if excess_count == 0 { 0 } else { (excess_count + IMAGE_COUNT_QUANTUM - 1) / IMAGE_COUNT_QUANTUM * IMAGE_COUNT_QUANTUM };
    let remove_bytes = if excess_bytes == 0 { 0 } else { (excess_bytes + bq - 1) / bq * bq };
    let (mut count, mut removed) = (0usize, 0u64);
    for &b in lengths {
        if count >= remove_count && (remove_bytes == 0 || if bq == 1 { removed >= remove_bytes } else { removed > remove_bytes }) {
            break;
        }
        removed += b;
        count += 1;
    }
    count
}

/// dsh-llm `offloadedImageText` for a user or tool image, from its handle text
/// (`Image <identity>; request preview WxHpx.<access>`, attach.rs `image_text`, mcp.rs `handle_text`).
fn offloaded_user_image(handle: Option<&str>, data: &str) -> String {
    if let Some(h) = handle.and_then(|h| h.strip_prefix("Image ")) {
        if let Some((id, rest)) = h.split_once("; request preview ") {
            if let Some((_, access)) = rest.split_once("px.") {
                return format!("[image omitted to fit request image limits; {}.{}]", id, access);
            }
        }
    }
    let sha = crate::attach::hex(&crate::attach::sha256(&crate::img::b64_decode(data).unwrap_or_default()));
    format!("[image omitted to fit request image limits; sha256:{}. No local normalized image path is available; ask the user to attach it again if needed.]", sha)
}

const COMPACTION_INSTRUCTION: &str = "You are now acting as a compaction engine for this AI coding assistant. Condense the conversation ABOVE into a structured checkpoint that lets another model resume the work with no loss of essential context.

Output EXACTLY the Markdown structure below: keep every section, in order. Use terse bullets, not prose paragraphs. Write \"(none)\" for an empty section — never drop a section.

## Primary Request and Intent
- [the user's original and evolving goals; quote verbatim where the exact wording matters]

## Key Technical Concepts
- [technologies, frameworks, patterns, and conventions in play]

## Files and Code
- [exact path: why it matters, key changes or snippets]

## Errors and Fixes
- [error: how it was resolved, plus any related user feedback]

## Pending Jobs
- [explicitly requested work not yet completed]

## Current Work
- [precisely what was in progress at this checkpoint]

## Next Step
- [the single next action, directly in line with the most recent request, or \"(none)\"]

## Critical Context
- [decisions and their rationale, constraints, user preferences, open questions, data needed to continue]

Rules:
- Write concise English engineering prose. Preserve exact file paths, commands, error strings, identifiers, numeric values, function signatures, and syntax fragments.
- Capture user feedback and explicit instructions faithfully, especially corrections.
- Do NOT mention this summarization request or that the context was compacted.
- Output only the checkpoint text: do not call any tool or take any other action.
- If the conversation already contains a <compacted-summary> block, it is a PRIOR checkpoint. Do not copy it forward verbatim: preserve still-true facts, drop stale ones, and merge newer information into a single consolidated summary under the same structure.";

const CHECKPOINT_PREAMBLE: &str = "This is an automatically generated checkpoint condensing an earlier span of the conversation to free up context. Treat the captured context as established background and build on it without restating it. Continue the task directly from the messages that follow, without acknowledging this checkpoint.";

pub fn rand64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn new_session_id() -> String {
    let (a, b) = (rand64(), rand64());
    format!("session-{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xffff, a & 0xffff, b >> 48, b & 0xffff_ffff_ffff)
}

fn est_tokens(s: &str) -> u64 {
    (s.chars().count() as u64 + 3) / 4 + 4
}

fn msg_tokens(m: &Msg) -> u64 {
    match m {
        Msg::User(t) => t.iter().map(|x| est_tokens(x)).sum(),
        // an image costs at most 1024 vision tokens on DeepSeek (dsh deepSeekImageTokens)
        Msg::UserParts(ps) => ps.iter().map(|p| if let Part::Text(t) = p { est_tokens(t) } else { 1024 }).sum(),
        Msg::Assistant(bs) => bs
            .iter()
            .map(|b| match b {
                Block::Text(t) => est_tokens(t),
                Block::Reasoning { text, .. } => est_tokens(text),
                Block::ToolCall { name, args, .. } => est_tokens(name) + est_tokens(args),
            })
            .sum(),
        // DeepSeek charges at most 1024 vision tokens per image (dsh-llm-deepseek image-tokens).
        Msg::Tool { content, parts, .. } if parts.is_empty() => est_tokens(content),
        Msg::Tool { parts, .. } => parts.iter().map(|p| if let Part::Text(t) = p { est_tokens(t) } else { 1024 }).sum(),
        Msg::System(t) => est_tokens(t),
    }
}

pub struct Agent {
    pub cfg: Config,
    pub client: llm::Client,
    pub system: String,
    pub tools: Vec<ToolDef>,
    pub ctx: tools::Ctx,
    pub history: Vec<Msg>,
    /// Index in `history` of the retained runtime-context message and its text.
    rc_retained: Option<(usize, String)>,
    /// Last measured request size: (prompt+output tokens, history length after the reply).
    measured: Option<(u64, usize)>,
    pub totals: Usage,
    /// Called once, right before the next main-loop request goes out (session title).
    pub on_request: Option<Box<dyn FnOnce() + Send>>,
    /// Index in `history` where the current turn began: earlier messages are the completed
    /// turns a fork child is seeded with.
    pub turn_start: usize,
    /// How the last model reply stopped.
    pub last_stop: Option<Stop>,
    /// The system prompt without the plan-mode section.
    base_system: String,
    /// A main request has gone out (the head system prompt is fixed from then on).
    requested: bool,
    /// fork child: `system` and the in-history system messages came from the parent's seed
    pub(crate) seeded: bool,
    /// Effort recorded with the last request header (dsh writes a header when config changes).
    header_effort: String,
    /// The skill catalog last published: (history index while still visible, entries).
    catalog_visible: Option<(usize, Vec<(String, String)>)>,
    catalog_published: bool,
    /// `/name` gestures of the turn's human input, injected at its first step.
    gestures: Vec<String>,
}

impl Agent {
    /// A new agent with the MCP servers configured now (see `mcp::session`).
    pub fn new(cfg: Config, session_id: &str) -> Agent {
        let servers = crate::mcp::session(&cfg);
        Agent::with_mcp(cfg, session_id, servers)
    }

    /// A new agent with these MCP servers (a subagent shares its parent's).
    pub fn with_mcp(cfg: Config, session_id: &str, servers: Arc<crate::mcp::Servers>) -> Agent {
        let client = llm::Client {
            protocol: cfg.protocol,
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
            session_id: session_id.to_string(),
            proxy: cfg.llm_proxy.clone(),
            dump: cfg.dump_requests.clone(),
        };
        let mut system = SYSTEM_TEMPLATE.replace("{{model}}", &cfg.model);
        if tools::bash::NAME == "pwsh" {
            system = system.replacen(tools::bash::BASH_SECTION, tools::bash::PWSH_SECTION, 1);
        }
        let mut ctx = tools::Ctx::new(cfg.workdir.clone(), cfg.proxy.clone(), session_id);
        ctx.search = Some(tools::web::SearchCfg::new(cfg.protocol, &cfg.base_url, &cfg.api_key, cfg.llm_proxy.clone()));
        let mut defs = tools::defs();
        // MCP tools (Cua Driver's and the configured servers') join the list, which stays sorted by
        // name as dsh's registry is (the built-in list already is, so no server = the same request
        // as before); dsh's MCP_SERVERS sections follow the rest, joined by a blank line.
        if !servers.list.is_empty() {
            defs.extend(servers.defs());
            defs.sort_by(|a, b| a.name.cmp(&b.name));
            for sec in servers.sections() {
                system = format!("{}\n\n{}", system, sec);
            }
        }
        ctx.mcp = servers;
        Agent {
            client,
            base_system: system.clone(),
            system,
            tools: defs,
            ctx,
            history: Vec::new(),
            rc_retained: None,
            measured: None,
            totals: Usage::default(),
            on_request: None,
            turn_start: 0,
            last_stop: None,
            requested: false,
            seeded: false,
            header_effort: cfg.effort.clone(),
            catalog_visible: None,
            catalog_published: false,
            gestures: Vec::new(),
            cfg,
        }
    }

    /// Runtime-context snapshot (dsh's system-prompt contexts). We only contribute the
    /// working directory: there is no file sandbox or approval policy in this agent.
    pub fn runtime_context(&self) -> String {
        let mut parts = vec![RC_HEADER.to_string(), format!("Current working directory: {}.", Json::Str(self.ctx.cwd().to_string_lossy().to_string()).to_string())];
        if let Some(l) = &self.ctx.sub {
            parts.extend(crate::subagent::depth_context(l.depth));
        }
        parts.join("\n\n")
    }

    /// The system prompt for a mode: dsh's plan-policy section (order 500) follows the persona
    /// paragraphs; its trailing newline is kept, as dsh's section join does not trim.
    pub fn render_system(&self, plan: bool) -> String {
        if !plan {
            return self.base_system.clone();
        }
        let mut parts = self.base_system.splitn(3, "\n\n");
        let (a, b, rest) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        format!("{}\n\n{}\n\n{}\n\n{}", a, b, crate::plan::POLICY, rest)
    }

    /// dsh SystemPromptProjection (in-history route): a changed prompt is appended to history as
    /// a system message; the head stays. Before the first request the head itself is set.
    fn project_system(&mut self, emit: &mut dyn FnMut(Json)) {
        let rendered = self.render_system(self.ctx.plan.effective());
        if !self.requested && !self.seeded {
            self.system = rendered;
            return;
        }
        let latest = self.history.iter().rev().find_map(|m| if let Msg::System(t) = m { Some(t.as_str()).filter(|t| !t.is_empty()) } else { None }).unwrap_or(&self.system);
        if latest != rendered {
            emit(Json::obj().with("t", "system_update").with("plan", self.ctx.plan.effective()));
            self.history.push(Msg::System(rendered));
        }
    }

    /// A new request series (a goal round): in-history system updates fold back into the head.
    fn new_series(&mut self) {
        let rendered = self.render_system(self.ctx.plan.effective());
        if self.history.iter().any(|m| matches!(m, Msg::System(_))) {
            let old = std::mem::take(&mut self.history);
            let mut map = Vec::with_capacity(old.len());
            for m in old {
                map.push(self.history.len());
                if !matches!(m, Msg::System(_)) {
                    self.history.push(m);
                }
            }
            self.rc_retained = self.rc_retained.take().map(|(i, t)| (map[i], t));
            self.catalog_visible = self.catalog_visible.take().map(|(i, e)| (map[i], e));
            self.measured = None;
        }
        if self.requested {
            self.system = rendered;
            self.ctx.plan.header();
        }
    }

    /// Skill catalog reminder when the listed entries changed, then the turn's `/name` skills.
    fn project_skills(&mut self) {
        let skills = crate::skill::discover(&self.ctx.cwd());
        let entries = crate::skill::catalog_entries(&skills);
        if self.catalog_visible.as_ref().map(|v| &v.1) != Some(&entries) && (self.catalog_published || !entries.is_empty()) {
            self.history.push(Msg::User(vec![crate::skill::catalog_message(&entries, self.catalog_published)]));
            self.catalog_visible = Some((self.history.len() - 1, entries));
            self.catalog_published = true;
        }
        for name in std::mem::take(&mut self.gestures) {
            if let Some(c) = skills.iter().find(|s| s.name == name && s.user_invocable).and_then(crate::skill::skill_content) {
                self.history.push(Msg::User(vec![c]));
            }
        }
    }

    fn project_runtime_context(&mut self) {
        let rc = self.runtime_context();
        if self.rc_retained.as_ref().map(|r| r.1 == rc).unwrap_or(false) {
            return;
        }
        self.history.push(Msg::User(vec![rc.clone()]));
        self.rc_retained = Some((self.history.len() - 1, rc));
    }

    fn request<'a>(&'a self, messages: &'a [Msg], max_tokens: u64, compaction: bool, abort: &'a AtomicBool) -> llm::Req<'a> {
        llm::Req { model: &self.cfg.model, system: &self.system, messages, tools: &self.tools, max_tokens, effort: &self.cfg.effort, compaction, abort }
    }

    /// Run one user turn to completion (until the model stops calling tools).
    pub fn turn(&mut self, text: &str, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        self.turn_with(Msg::User(vec![text.to_string()]), abort, emit)
    }

    /// Run one user turn whose input is `Msg::User` or `Msg::UserParts` (attachments).
    pub fn turn_with(&mut self, input: Msg, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        self.turn_start = self.history.len();
        self.ctx.goal.lock().unwrap().auth = crate::goal::Auth::Human;
        // next-step inbox messages (a plan-mode narration) come before the new turn's input
        self.claim_notices(emit);
        let texts: Vec<&str> = match &input {
            Msg::User(t) => t.iter().map(|s| s.as_str()).collect(),
            Msg::UserParts(ps) => ps.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect(),
            _ => Vec::new(),
        };
        self.gestures = crate::skill::gestures(&texts);
        self.history.push(input);
        let r = self.run(abort, emit);
        self.after_turn(&r);
        r
    }

    /// Start the goal's next automatic round when one is due; None when there is none.
    pub fn goal_round(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Option<Result<(), String>> {
        let prompt = self.ctx.goal.lock().unwrap().next_round()?;
        self.turn_start = self.history.len();
        self.new_series();
        emit(Json::obj().with("t", "goal_round").with("text", prompt.as_str()));
        self.history.push(Msg::User(vec![prompt]));
        let r = self.run(abort, emit);
        self.after_turn(&r);
        Some(r)
    }

    /// dsh goal-round-driver bookkeeping when a turn ends.
    fn after_turn(&mut self, r: &Result<(), String>) {
        let mut g = self.ctx.goal.lock().unwrap();
        let round = matches!(g.auth, crate::goal::Auth::Round { .. });
        match r {
            Err(e) if e == llm::ABORTED && round => g.round_stopped(),
            Err(_) => g.disarm(),
            Ok(()) if self.last_stop == Some(Stop::MaxTokens) => g.disarm(),
            Ok(()) => {}
        }
        g.auth = crate::goal::Auth::None;
    }

    /// A turn opened by pending completion notices while idle (dsh `followup` wakeup).
    pub fn wake(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        if !self.ctx.jobs.has_notices() {
            return Ok(());
        }
        self.turn_start = self.history.len();
        self.ctx.goal.lock().unwrap().auth = crate::goal::Auth::None;
        let r = self.run(abort, emit);
        self.after_turn(&r);
        r
    }

    fn claim_notices(&mut self, emit: &mut dyn FnMut(Json)) {
        for n in self.ctx.jobs.take_notices() {
            emit(Json::obj().with("t", "notice").with("text", n.join("\n")));
            self.history.push(Msg::User(n));
        }
    }

    fn run(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        loop {
            if abort.load(Ordering::Relaxed) {
                return Err(llm::ABORTED.into());
            }
            self.offload_images(emit);
            if let Err(e) = self.maybe_compact(abort, emit) {
                emit(Json::obj().with("t", "error").with("msg", format!("上下文压缩失败：{}；继续执行", e)));
            }
            self.claim_notices(emit);
            self.project_runtime_context();
            self.project_skills();
            if let Some(n) = self.ctx.plan.on_step() {
                emit(Json::obj().with("t", "notice").with("text", n));
                self.history.push(Msg::User(vec![n.to_string()]));
            }
            self.project_system(emit);
            if !self.requested || self.cfg.effort != self.header_effort {
                // dsh writes a request header on the first request and on config changes
                self.ctx.plan.header();
                self.header_effort = self.cfg.effort.clone();
            }
            self.requested = true;
            // fires once the main request has gone out (first stream event), as dsh starts the
            // title request after the main request's header is logged
            let mut hook = self.on_request.take();
            let mut cur_tool = String::new();
            let reply = {
                let req = self.request(&self.history, self.cfg.max_tokens, false, abort);
                let mut on = |ev: Ev| {
                    if !matches!(ev, Ev::Retry { .. }) {
                        if let Some(f) = hook.take() {
                            f();
                        }
                    }
                    match ev {
                    Ev::Retry { attempt, max, delay_ms, reason } => {
                        emit(Json::obj().with("t", "retry").with("attempt", attempt as u64).with("max", max as u64).with("delay_ms", delay_ms).with("reason", reason))
                    }
                    Ev::Text(t) => emit(Json::obj().with("t", "text").with("d", t)),
                    Ev::Reasoning(t) => emit(Json::obj().with("t", "reasoning").with("d", t)),
                    Ev::ToolStart { id, name } => {
                        cur_tool = id.to_string();
                        emit(Json::obj().with("t", "tool_start").with("id", id).with("name", name))
                    }
                    Ev::ToolArgs(a) => emit(Json::obj().with("t", "tool_args").with("id", cur_tool.as_str()).with("d", a)),
                    }
                };
                let r = self.client.stream(&req, &mut on);
                drop(on);
                if let Some(f) = hook.take() {
                    if r.is_ok() {
                        f();
                    } else {
                        self.on_request = Some(f);
                    }
                }
                r?
            };
            let u = &reply.usage;
            self.totals.prompt += u.prompt;
            self.totals.cache_hit += u.cache_hit;
            self.totals.output += u.output;
            emit(Json::obj().with("t", "usage").with("prompt", u.prompt).with("cache_hit", u.cache_hit).with("output", u.output));
            let calls: Vec<(String, String, String)> = reply
                .blocks
                .iter()
                .filter_map(|b| match b {
                    Block::ToolCall { id, name, args } => Some((id.clone(), name.clone(), args.clone())),
                    _ => None,
                })
                .collect();
            self.last_stop = Some(reply.stop);
            self.history.push(Msg::Assistant(reply.blocks));
            self.measured = Some((u.prompt + u.output, self.history.len()));
            if calls.is_empty() {
                if reply.stop == Stop::MaxTokens {
                    emit(Json::obj().with("t", "error").with("msg", "模型输出达到 max_tokens 上限，本轮结束"));
                }
                if self.ctx.jobs.has_notices() {
                    continue;
                }
                return Ok(());
            }
            let outs = self.exec_calls(&calls, abort, emit);
            for ((id, _, _), out) in calls.into_iter().zip(outs) {
                self.history.push(Msg::Tool { id, content: out.text, is_error: out.is_error, parts: out.parts });
            }
            if self.ctx.plan.conclude.swap(false, Ordering::SeqCst) {
                // a dismissed plan review ends the turn without another request
                return Ok(());
            }
        }
    }

    /// Run one step's calls: exclusive barriers alone, consecutive concurrency-safe calls in a
    /// pool of at most MAX_PARALLEL_TOOL_CALLS; results returned (and emitted) in model order.
    pub fn exec_calls(&self, calls: &[(String, String, String)], abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Vec<tools::Output> {
        let skipped = || tools::Output { text: "Error: tool call aborted before dispatch".into(), is_error: true, parts: Vec::new() };
        let mut outs: Vec<tools::Output> = Vec::with_capacity(calls.len());
        let mut i = 0;
        while i < calls.len() {
            let mut j = i + 1;
            if tools::concurrency_safe(&calls[i].1) {
                while j < calls.len() && tools::concurrency_safe(&calls[j].1) {
                    j += 1;
                }
            }
            let group = &calls[i..j];
            let mut slots: Vec<Option<tools::Output>> = (0..group.len()).map(|_| None).collect();
            let mut committed = 0;
            let (ctx, defs, cfg) = (&self.ctx, &self.tools, &self.cfg);
            let seed = (self.system.as_str(), &self.history[..self.turn_start.min(self.history.len())]);
            std::thread::scope(|sc| {
                let (tx, rx) = std::sync::mpsc::channel::<(usize, tools::Output)>();
                let (mut next, mut inflight) = (0, 0);
                loop {
                    while next < group.len() && inflight < MAX_PARALLEL_TOOL_CALLS && !abort.load(Ordering::Relaxed) {
                        let (id, name, args) = &group[next];
                        emit(Json::obj().with("t", "tool_call").with("id", id.as_str()).with("name", name.as_str()).with("args", args.as_str()));
                        if group.len() == 1 {
                            // exclusive barrier: run inline so tool hooks reach the UI
                            let mut hook = |h: tools::Hook| match h {
                                tools::Hook::Todos(t) => emit(Json::obj().with("t", "todos").with("todos", t.clone())),
                                tools::Hook::PlanReview(p) => emit(Json::obj().with("t", "plan_review").with("plan", p)),
                            };
                            slots[0] = Some(dispatch(ctx, defs, cfg, seed, name, args, abort, &mut hook));
                        } else {
                            let tx = tx.clone();
                            let k = next;
                            sc.spawn(move || {
                                let out = dispatch(ctx, defs, cfg, seed, name, args, abort, &mut |_| {});
                                let _ = tx.send((k, out));
                            });
                            inflight += 1;
                        }
                        next += 1;
                    }
                    while committed < next {
                        match slots[committed].take() {
                            Some(out) => {
                                let id = group[committed].0.as_str();
                                let mut ev = Json::obj().with("t", "tool_result").with("id", id).with("content", out.text.as_str()).with("is_error", out.is_error);
                                let n = out.parts.iter().filter(|p| matches!(p, Part::Image(_))).count();
                                if n > 0 {
                                    ev.set("images", n);
                                }
                                emit(ev);
                                outs.push(out);
                                committed += 1;
                            }
                            None => break,
                        }
                    }
                    if inflight == 0 {
                        break;
                    }
                    if let Ok((k, out)) = rx.recv() {
                        inflight -= 1;
                        slots[k] = Some(out);
                    }
                }
            });
            for (id, _, _) in &group[committed..] {
                let out = skipped();
                emit(Json::obj().with("t", "tool_result").with("id", id.as_str()).with("content", out.text.as_str()).with("is_error", out.is_error));
                outs.push(out);
            }
            i = j;
        }
        outs
    }

    /// dsh-compaction-image-offload, planned before dispatch instead of after the route's rejection:
    /// once the retained images (base64 bytes, user and tool images alike, oldest first) exceed
    /// `image_budget`, the oldest are replaced by placeholder text in whole quanta of half the budget
    /// (dsh's inline ratio 20 MB / 10 MB), permanently. Doing it in batches keeps the prompt prefix,
    /// and with it the provider cache, unchanged between batches.
    fn offload_images(&mut self, emit: &mut dyn FnMut(Json)) {
        let mut at: Vec<(usize, usize, u64)> = Vec::new();
        for (i, m) in self.history.iter().enumerate() {
            let parts = match m {
                Msg::UserParts(p) => p,
                Msg::Tool { parts, .. } => parts,
                _ => continue,
            };
            for (j, p) in parts.iter().enumerate() {
                if let Part::Image(im) = p {
                    at.push((i, j, im.data.len() as u64));
                }
            }
        }
        let lengths: Vec<u64> = at.iter().map(|x| x.2).collect();
        let n = offload_count(&lengths, self.cfg.image_budget, (self.cfg.image_budget / 2).max(1));
        if n == 0 {
            return;
        }
        let mut bytes = 0;
        for &(i, j, len) in &at[..n] {
            bytes += len;
            // user and tool images alike carry their handle text right before them (dsh)
            let p = match &mut self.history[i] {
                Msg::UserParts(p) => p,
                Msg::Tool { parts, .. } => parts,
                _ => continue,
            };
            let handle = if j > 0 { if let Part::Text(t) = &p[j - 1] { Some(t.clone()) } else { None } } else { None };
            if let Part::Image(im) = &p[j] {
                p[j] = Part::Text(offloaded_user_image(handle.as_deref(), &im.data));
            }
        }
        self.measured = None;
        eprintln!("dongle: offloaded {} oldest image(s), {} base64 bytes ({} kept)", n, bytes, at.len() - n);
        emit(Json::obj().with("t", "offload").with("images", n).with("bytes", bytes).with("kept", at.len() - n));
    }

    fn measure(&self) -> u64 {
        match self.measured {
            Some((base, len)) if len <= self.history.len() => base + self.history[len..].iter().map(msg_tokens).sum::<u64>(),
            _ => est_tokens(&self.system) + self.tools.iter().map(|t| est_tokens(&t.description) + est_tokens(&t.schema.to_string())).sum::<u64>() + self.history.iter().map(msg_tokens).sum::<u64>(),
        }
    }

    fn maybe_compact(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        let cw = self.cfg.context_window;
        let budget = cw.saturating_sub(self.cfg.max_tokens);
        let threshold = ((cw as f64 * THRESHOLD_RATIO) as u64).min(budget.saturating_sub(HEADROOM));
        let retain = (budget as f64 * RETAIN_RATIO) as u64;
        if threshold == 0 || self.measure() < threshold {
            return Ok(());
        }
        // tool-result pruner first
        let mut pruned = false;
        for m in self.history.iter_mut() {
            if let Msg::Tool { content, .. } = m {
                let n = content.chars().count();
                if n > PRUNE_THRESHOLD {
                    let head: String = content.chars().take(PRUNE_HEAD).collect();
                    let tail: String = content.chars().skip(n - PRUNE_TAIL).collect();
                    *content = format!("{}{}{}", head, PRUNE_MARKER, tail);
                    pruned = true;
                }
            }
        }
        if pruned {
            self.measured = None;
            if self.measure() < threshold {
                return Ok(());
            }
        }
        // retained tail, never splitting a tool call from its results
        let mut acc = 0;
        let mut keep_from = self.history.len();
        for i in (0..self.history.len()).rev() {
            acc += msg_tokens(&self.history[i]);
            keep_from = i;
            if acc >= retain {
                break;
            }
        }
        while keep_from > 0 && matches!(self.history[keep_from], Msg::Tool { .. }) {
            keep_from -= 1;
        }
        if keep_from == 0 {
            return Ok(());
        }
        let mut msgs: Vec<Msg> = self.history[..keep_from].to_vec();
        msgs.push(Msg::User(vec![COMPACTION_INSTRUCTION.to_string()]));
        let req = self.request(&msgs, HEADROOM, true, abort);
        let reply = self.client.stream(&req, &mut |_| {})?;
        if reply.stop == Stop::MaxTokens {
            return Err("summarization truncated at the token cap (incomplete checkpoint)".into());
        }
        let summary: Vec<String> = reply.blocks.into_iter().filter_map(|b| if let Block::Text(t) = b { Some(t) } else { None }).collect();
        if summary.iter().all(|s| s.trim().is_empty()) {
            return Err("summarization produced no text summary content".into());
        }
        let mut cp = vec![format!("{}\n\n<compacted-summary>", CHECKPOINT_PREAMBLE)];
        cp.extend(summary);
        cp.push("</compacted-summary>".into());
        let tail = self.history.split_off(keep_from);
        self.history = vec![Msg::User(cp)];
        self.history.extend(tail);
        self.rc_retained = match self.rc_retained.take() {
            Some((i, t)) if i >= keep_from => Some((i - keep_from + 1, t)),
            _ => None,
        };
        self.catalog_visible = match self.catalog_visible.take() {
            Some((i, e)) if i >= keep_from => Some((i - keep_from + 1, e)),
            _ => None,
        };
        self.measured = None;
        emit(Json::obj().with("t", "compaction").with("shadowed", keep_from).with("cache_hit", reply.usage.cache_hit).with("prompt", reply.usage.prompt));
        Ok(())
    }
}

fn parts_to_json(ps: &[Part]) -> Vec<Json> {
    ps.iter()
        .map(|p| match p {
            Part::Text(t) => Json::obj().with("type", "text").with("text", t.as_str()),
            Part::Image(im) => Json::obj().with("type", "image").with("media_type", im.media_type.as_str()).with("data", im.data.as_str()),
        })
        .collect()
}

fn parts_from_json(j: &Json) -> Vec<Part> {
    let s = |o: &Json, k: &str| o.str(k).unwrap_or("").to_string();
    j.as_arr()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|p| match p.str("type").unwrap_or("") {
            "image" => Part::Image(llm::Image { media_type: s(p, "media_type"), data: s(p, "data") }),
            _ => Part::Text(s(p, "text")),
        })
        .collect()
}

/// Run one tool call; the delegation tools also need the agent's config and completed turns.
#[allow(clippy::too_many_arguments)]
fn dispatch(ctx: &tools::Ctx, defs: &[ToolDef], cfg: &Config, seed: (&str, &[Msg]), name: &str, args: &str, abort: &AtomicBool, hook: &mut dyn FnMut(tools::Hook)) -> tools::Output {
    match name {
        "subagent" | "subagent_fork" => match tools::check_args(defs, name, args) {
            Ok(a) => tools::output(crate::subagent::delegate(ctx, cfg, seed, name == "subagent_fork", &a)),
            Err(o) => o,
        },
        _ => tools::run(ctx, defs, name, args, abort, hook),
    }
}

pub fn history_to_json(h: &[Msg]) -> Json {
    Json::Arr(
        h.iter()
            .map(|m| match m {
                Msg::User(t) => Json::obj().with("role", "user").with("texts", t.iter().map(|s| Json::from(s.as_str())).collect::<Vec<_>>()),
                Msg::UserParts(ps) => Json::obj().with("role", "user").with("parts", parts_to_json(ps)),
                Msg::Tool { id, content, is_error, parts } => {
                    let mut o = Json::obj().with("role", "tool").with("id", id.as_str()).with("content", content.as_str()).with("is_error", *is_error);
                    if !parts.is_empty() {
                        o.set("parts", parts_to_json(parts));
                    }
                    o
                }
                Msg::System(t) => Json::obj().with("role", "system").with("text", t.as_str()),
                Msg::Assistant(bs) => Json::obj().with(
                    "role",
                    "assistant",
                ).with(
                    "blocks",
                    bs.iter()
                        .map(|b| match b {
                            Block::Text(t) => Json::obj().with("type", "text").with("text", t.as_str()),
                            Block::Reasoning { text, sig } => {
                                let mut o = Json::obj().with("type", "reasoning").with("text", text.as_str());
                                if let Some(s) = sig {
                                    o.set("sig", s.as_str());
                                }
                                o
                            }
                            Block::ToolCall { id, name, args } => Json::obj().with("type", "tool_call").with("id", id.as_str()).with("name", name.as_str()).with("args", args.as_str()),
                        })
                        .collect::<Vec<_>>(),
                ),
            })
            .collect(),
    )
}

pub fn history_from_json(j: &Json) -> Vec<Msg> {
    let s = |o: &Json, k: &str| o.str(k).unwrap_or("").to_string();
    j.as_arr()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|m| match m.str("role").unwrap_or("") {
            "tool" => Msg::Tool {
                id: s(m, "id"),
                content: s(m, "content"),
                is_error: m.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false),
                parts: match (m.get("parts"), m.get("images").and_then(|a| a.as_arr())) {
                    (Some(p), _) => parts_from_json(p),
                    // sessions saved before parts: the text, then the images
                    (None, Some(imgs)) if !imgs.is_empty() => std::iter::once(Part::Text(s(m, "content")))
                        .chain(imgs.iter().map(|im| Part::Image(llm::Image { media_type: s(im, "media_type"), data: s(im, "data") })))
                        .collect(),
                    _ => Vec::new(),
                },
            },
            "system" => Msg::System(s(m, "text")),
            "assistant" => Msg::Assistant(
                m.get("blocks")
                    .and_then(|b| b.as_arr())
                    .map(|a| a.as_slice())
                    .unwrap_or(&[])
                    .iter()
                    .map(|b| match b.str("type").unwrap_or("") {
                        "reasoning" => Block::Reasoning { text: s(b, "text"), sig: b.str("sig").map(|x| x.to_string()) },
                        "tool_call" => Block::ToolCall { id: s(b, "id"), name: s(b, "name"), args: s(b, "args") },
                        _ => Block::Text(s(b, "text")),
                    })
                    .collect(),
            ),
            "user" if m.get("parts").is_some() => Msg::UserParts(parts_from_json(m.get("parts").unwrap())),
            _ => Msg::User(m.get("texts").and_then(|t| t.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str().map(|y| y.to_string())).collect()).unwrap_or_default()),
        })
        .collect()
}

/// A UI session: one agent plus its event log for streaming to browsers.
pub struct Session {
    pub id: String,
    created: u64,
    title: Mutex<String>,
    /// Working directory, fixed for the session's life (chosen before its first message).
    pub workdir: String,
    agent: Mutex<Agent>,
    log: Mutex<Vec<Json>>,
    cv: Condvar,
    busy: AtomicBool,
    abort: Arc<AtomicBool>,
    store: Arc<dyn Store>,
    jobs: Arc<tools::jobs::Jobs>,
    waker_set: AtomicBool,
    /// Subagents started from this session.
    pub tree: Arc<crate::subagent::Tree>,
    /// MCP servers that could not be used, for the chat page's one-line notice.
    mcp: Arc<crate::mcp::Servers>,
    /// The root agent's plan mode and goal (shared with its tools).
    plan_goal: (Arc<crate::plan::Plan>, Arc<Mutex<crate::goal::State>>),
}

impl Session {
    pub fn new(cfg: Config, store: Arc<dyn Store>) -> Session {
        let id = new_session_id();
        let mut agent = Agent::new(cfg, &id);
        let tree = crate::subagent::Tree::new();
        tree.attach_root(&mut agent);
        agent.ctx.plan.answerer.store(true, Ordering::SeqCst);
        Session {
            mcp: agent.ctx.mcp.clone(),
            plan_goal: (agent.ctx.plan.clone(), agent.ctx.goal.clone()),
            tree,
            jobs: agent.ctx.jobs.clone(),
            waker_set: AtomicBool::new(false),
            workdir: agent.cfg.workdir.to_string_lossy().into_owned(),
            agent: Mutex::new(agent),
            id,
            created: now_ms(),
            title: Mutex::new(String::new()),
            log: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            busy: AtomicBool::new(false),
            abort: Arc::new(AtomicBool::new(false)),
            store,
        }
    }

    pub fn restore(mut cfg: Config, store: Arc<dyn Store>, rec: Record) -> Session {
        if !rec.workdir.is_empty() {
            cfg.workdir = rec.workdir.clone().into();
        }
        let workdir = cfg.workdir.to_string_lossy().into_owned();
        let mut agent = Agent::new(cfg, &rec.id);
        agent.history = history_from_json(&rec.history);
        let tree = crate::subagent::Tree::new();
        tree.attach_root(&mut agent);
        agent.ctx.plan.answerer.store(true, Ordering::SeqCst);
        Session {
            mcp: agent.ctx.mcp.clone(),
            plan_goal: (agent.ctx.plan.clone(), agent.ctx.goal.clone()),
            tree,
            jobs: agent.ctx.jobs.clone(),
            waker_set: AtomicBool::new(false),
            agent: Mutex::new(agent),
            id: rec.id,
            created: rec.created,
            title: Mutex::new(rec.title),
            workdir,
            log: Mutex::new(rec.events),
            cv: Condvar::new(),
            busy: AtomicBool::new(false),
            abort: Arc::new(AtomicBool::new(false)),
            store,
        }
    }

    pub fn persist(&self) {
        let history = self.agent.try_lock().map(|a| history_to_json(&a.history)).unwrap_or(Json::Arr(vec![]));
        self.store.save(&Record { id: self.id.clone(), title: self.title.lock().unwrap().clone(), created: self.created, workdir: self.workdir.clone(), history, events: self.log.lock().unwrap().clone() });
    }

    fn emit(&self, e: Json) {
        self.log.lock().unwrap().push(e);
        self.cv.notify_all();
    }

    /// Events after index `n`, blocking up to `wait` for new ones.
    pub fn events_since(&self, n: usize, wait: Duration) -> Vec<Json> {
        let mut l = self.log.lock().unwrap();
        if l.len() <= n {
            l = self.cv.wait_timeout(l, wait).unwrap().0;
        }
        l.get(n..).map(|s| s.to_vec()).unwrap_or_default()
    }

    /// Search: does the title or any user/assistant text contain `q` (lowercase)?
    pub fn matches(&self, q: &str) -> bool {
        if self.title.lock().unwrap().to_lowercase().contains(q) {
            return true;
        }
        let mut all = String::new();
        for e in self.log.lock().unwrap().iter() {
            match e.str("t") {
                Some("user") => {
                    all.push('\n');
                    all.push_str(e.str("text").unwrap_or(""));
                    all.push('\n');
                }
                Some("text") => all.push_str(e.str("d").unwrap_or("")),
                _ => {}
            }
        }
        all.to_lowercase().contains(q)
    }

    pub fn abort(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }

    /// Start a turn. `input` replaces the plain-text user message when there are attachments; `atts` is
    /// their display form for the UI event log; `effort` overrides the session's reasoning effort.
    pub fn start_turn(self: &Arc<Self>, text: String, input: Option<Msg>, atts: Json, effort: Option<String>) -> bool {
        if self.busy.swap(true, Ordering::SeqCst) {
            return false;
        }
        if !self.waker_set.swap(true, Ordering::SeqCst) {
            // subagent events go to this session's log, tagged with the agent id
            let weak = Arc::downgrade(self);
            self.tree.set_sink(Arc::new(move |e| {
                if let Some(me) = weak.upgrade() {
                    me.emit(e);
                }
            }));
            // completion notices arriving while idle open a turn (dsh tool-jobs `wakeup`)
            let weak = Arc::downgrade(self);
            self.jobs.set_waker(Box::new(move || {
                if let Some(me) = weak.upgrade() {
                    if !me.busy.swap(true, Ordering::SeqCst) {
                        me.spawn_run(None);
                    }
                }
            }));
        }
        self.abort.store(false, Ordering::Relaxed);
        let first = {
            let mut t = self.title.lock().unwrap();
            let first = t.is_empty();
            if first {
                *t = text.lines().next().unwrap_or("").chars().take(60).collect();
            }
            first
        };
        if first {
            // model title once the first main request has gone out; failure keeps the fallback
            let me = self.clone();
            let msg = match &input {
                Some(Msg::UserParts(ps)) => ps.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect::<Vec<_>>().join("\n"),
                _ => text.clone(),
            };
            let mut agent = self.agent.lock().unwrap();
            let (client, model) = (agent.client.clone(), agent.cfg.model.clone());
            agent.on_request = Some(Box::new(move || {
                std::thread::spawn(move || match crate::title::generate(&client, &model, &msg) {
                    Ok(t) => {
                        *me.title.lock().unwrap() = t.clone();
                        me.emit(Json::obj().with("t", "title").with("title", t));
                        me.persist();
                    }
                    Err(e) => eprintln!("dongle-agent: session title: {}", e),
                });
            }));
        }
        let mut ev = Json::obj().with("t", "user").with("text", text.as_str());
        if !matches!(atts, Json::Null) {
            ev.set("attachments", atts);
        }
        self.emit(ev);
        let input = input.unwrap_or_else(|| Msg::User(vec![text.clone()]));
        self.spawn_run(Some((input, effort)));
        true
    }

    /// Run a turn (a user message, or pending job notices) on a worker thread; `busy` is held.
    /// Is there work for an idle session: inbox messages, or a goal round with no children running?
    fn has_work(&self) -> bool {
        self.jobs.has_notices() || (self.goal_drivable() && !self.tree.any_running())
    }

    fn goal_drivable(&self) -> bool {
        self.plan_goal.1.lock().map(|g| g.drivable()).unwrap_or(false)
    }

    /// Run turns (a user message, inbox notices, goal rounds) on a worker thread; `busy` is held.
    fn spawn_run(self: &Arc<Self>, first: Option<(Msg, Option<String>)>) {
        self.emit(Json::obj().with("t", "busy").with("on", true));
        let me = self.clone();
        std::thread::spawn(move || {
            let mut first = first;
            loop {
                let abort = me.abort.clone();
                let r = {
                    let mut agent = me.agent.lock().unwrap();
                    match first.take() {
                        Some((input, effort)) => {
                            if let Some(e) = effort {
                                agent.cfg.effort = e;
                            }
                            agent.turn_with(input, &abort, &mut |e| me.emit(e))
                        }
                        None if me.jobs.has_notices() => agent.wake(&abort, &mut |e| me.emit(e)),
                        None if me.tree.any_running() => Ok(()),
                        None => agent.goal_round(&abort, &mut |e| me.emit(e)).unwrap_or(Ok(())),
                    }
                };
                if let Err(e) = r {
                    me.emit(Json::obj().with("t", "error").with("msg", e));
                }
                if !me.abort.load(Ordering::Relaxed) && me.has_work() {
                    me.emit_state();
                    continue;
                }
                me.emit(Json::obj().with("t", "busy").with("on", false));
                me.busy.store(false, Ordering::SeqCst);
                me.emit_state();
                me.persist();
                // a notice that landed after the turn's last check
                if !me.abort.load(Ordering::Relaxed) && me.has_work() && !me.busy.swap(true, Ordering::SeqCst) {
                    me.emit(Json::obj().with("t", "busy").with("on", true));
                    continue;
                }
                break;
            }
        });
    }

    /// Kick an idle session that has work (a created or resumed goal).
    pub fn kick(self: &Arc<Self>) {
        if self.has_work() && !self.busy.swap(true, Ordering::SeqCst) {
            self.abort.store(false, Ordering::Relaxed);
            self.spawn_run(None);
        }
    }

    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// Plan mode, the open plan review, the goal and the subagents, for the page.
    pub fn state_json(&self) -> Json {
        let plan = &self.plan_goal.0;
        let goal = self.plan_goal.1.lock().unwrap().goal.clone();
        let g = match goal {
            Some(g) => Json::obj().with("id", g.id.as_str()).with("objective", g.objective.as_str()).with("phase", g.phase).with("rounds", g.rounds_started).with("max", g.max_rounds).with("armed", g.armed).with("blocked", g.blocked.map(|b| b.1).unwrap_or_default()),
            None => Json::Null,
        };
        Json::obj().with("busy", self.busy()).with("plan", plan.effective()).with("review", plan.reviewing().map(Json::from).unwrap_or(Json::Null)).with("goal", g).with("agents", self.tree.to_json()).with("mcp_errors", self.mcp.failed_json())
    }

    /// Put the state in the event log when an MCP server could not be used (the page shows it).
    pub fn note_mcp(&self) {
        if !self.mcp.failed.is_empty() {
            self.emit_state();
        }
    }

    pub fn emit_state(&self) {
        let mut e = self.state_json();
        e.set("t", "state");
        self.emit(e);
    }

    /// `/plan [message]` and `/plan off` (dsh-plan-mode command): returns the UI text.
    pub fn set_plan(&self, active: bool) -> String {
        let (narration, text) = self.plan_goal.0.set(active, self.busy());
        if let Some(n) = narration {
            // dsh agent.inject: claimed at the next step, does not wake the agent
            self.jobs.push_quiet(vec![n.to_string()]);
        }
        self.emit_state();
        text.to_string()
    }

    pub fn answer_review(&self, a: crate::plan::Answer) -> bool {
        let ok = self.plan_goal.0.answer(a);
        self.emit_state();
        ok
    }

    /// Host goal actions (dsh `/goal` command and goal bar): invisible to the model.
    pub fn goal_action(self: &Arc<Self>, action: &str, objective: &str) -> Result<(), String> {
        let r = {
            let mut st = self.plan_goal.1.lock().unwrap();
            let cur = st.goal.as_ref().map(|g| (g.id.clone(), g.revision));
            match (action, cur) {
                ("create", _) => st.create(objective, None).map(|_| ()),
                ("pause", Some((id, rev))) => st.pause(&id, rev),
                ("resume", Some((id, rev))) => st.resume(&id, rev),
                ("clear", _) => {
                    st.clear();
                    Ok(())
                }
                _ => Err("no current goal".into()),
            }
        };
        if r.is_ok() && action == "pause" && self.busy() {
            // a host pause cancels the running turn
            self.abort();
        }
        self.emit_state();
        if r.is_ok() && (action == "create" || action == "resume") {
            self.kick();
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Instant;

    fn agent() -> Agent {
        let (mut cfg, _) = Config::load(&[]).unwrap();
        let d = std::env::temp_dir().join(format!("dongle-agent-test-{:x}", rand64()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("x.txt"), "hello\n").unwrap();
        cfg.workdir = d;
        cfg.proxy = None;
        // no MCP: the driver and the server pool are process-wide and would leak between tests
        Agent::with_mcp(cfg, "session-test", std::sync::Arc::new(crate::mcp::Servers::default()))
    }

    /// HTTP server answering every request after `delay` with the request path as the body.
    fn slow_server(delay: Duration) -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut s = s;
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split(' ').nth(1).unwrap_or("/").to_string();
                    std::thread::sleep(delay);
                    let body = format!("page {}", path);
                    let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                });
            }
        });
        port
    }

    fn call(id: &str, name: &str, args: Json) -> (String, String, String) {
        (id.to_string(), name.to_string(), args.to_string())
    }

    #[test]
    fn safe_calls_run_in_parallel_pools_with_barriers_in_model_order() {
        let a = agent();
        let port = slow_server(Duration::from_millis(400));
        let url = |p: &str| Json::obj().with("url", format!("http://127.0.0.1:{}/{}", port, p));
        let calls = vec![
            call("c1", "web_fetch", url("a")),
            call("c2", "web_fetch", url("b")),
            call("c3", "read", Json::obj().with("file_path", "x.txt")),
            call("c4", "bash", Json::obj().with("description", "d").with("command", "echo barrier")),
            call("c5", "web_fetch", url("c")),
            call("c6", "web_fetch", url("d")),
        ];
        let mut events = Vec::new();
        let t = Instant::now();
        let outs = a.exec_calls(&calls, &AtomicBool::new(false), &mut |e| events.push(e));
        let ms = t.elapsed().as_millis();
        // two pools of ~400 ms each; serial would be >= 1600 ms
        assert!(ms < 1300, "took {} ms", ms);
        assert!(ms >= 800, "took {} ms", ms);
        assert!(outs[0].text.contains("page /a") && outs[1].text.contains("page /b"), "{}", outs[0].text);
        assert!(outs[2].text.contains("hello"), "{}", outs[2].text);
        assert_eq!(outs[3].text, "barrier\n");
        assert!(outs[4].text.contains("page /c") && outs[5].text.contains("page /d"));
        let results: Vec<String> = events.iter().filter(|e| e.str("t") == Some("tool_result")).map(|e| e.str("id").unwrap().to_string()).collect();
        assert_eq!(results, ["c1", "c2", "c3", "c4", "c5", "c6"]);
    }

    #[test]
    fn pool_caps_at_ten_and_abort_skips_unstarted() {
        let a = agent();
        let port = slow_server(Duration::from_millis(300));
        let calls: Vec<_> = (0..12).map(|i| call(&format!("c{}", i), "web_fetch", Json::obj().with("url", format!("http://127.0.0.1:{}/{}", port, i)))).collect();
        let t = Instant::now();
        let outs = a.exec_calls(&calls, &AtomicBool::new(false), &mut |_| {});
        let ms = t.elapsed().as_millis();
        assert!((550..1100).contains(&ms), "12 calls with a pool of 10 should take two rounds, took {} ms", ms);
        assert!(outs[11].text.contains("page /11"));
        let outs = a.exec_calls(&calls[..2], &AtomicBool::new(true), &mut |_| {});
        assert_eq!(outs[0].text, "Error: tool call aborted before dispatch");
    }

    #[test]
    fn notices_go_after_tool_results_and_before_runtime_context() {
        let mut a = agent();
        a.history.push(Msg::User(vec!["hi".into()]));
        a.project_runtime_context();
        a.history.push(Msg::Assistant(vec![Block::ToolCall { id: "t1".into(), name: "read".into(), args: "{\"path\":\"x.txt\"}".into() }]));
        a.history.push(Msg::Tool { id: "t1".into(), content: "ok".into(), is_error: false, parts: vec![] });
        a.ctx.jobs.push_notice("background job bash-0 (bash: x) finished [status: completed, exit code: 0]. Read its output with job_output.");
        let before = a.history.len();
        a.claim_notices(&mut |_| {});
        a.project_runtime_context();
        assert_eq!(a.history.len(), before + 1, "unchanged runtime context is not repeated");
        let abort = AtomicBool::new(false);
        let req = a.request(&a.history, 100, false, &abort);
        let body = llm::body_messages(&req);
        let msgs = body.get("messages").unwrap().as_arr().unwrap();
        assert_eq!(msgs.len(), 3);
        let last = msgs[2].get("content").unwrap().as_arr().unwrap();
        assert_eq!(last[0].str("type"), Some("tool_result"));
        assert_eq!(last[1].str("text"), Some("background job bash-0 (bash: x) finished [status: completed, exit code: 0]. Read its output with job_output."));
        assert!(!a.ctx.jobs.has_notices());
    }

    #[test]
    fn offload_count_is_dsh_prefix_count() {
        // dsh-llm offloadedImagePrefixCount with the inline budget 20 MiB / quantum 10 MiB
        assert_eq!(offload_count(&[1 << 20; 20], 20 << 20, 10 << 20), 0);
        // 21 MiB: excess 1 MiB rounds up to one 10 MiB quantum, removal must exceed it -> 11 images
        assert_eq!(offload_count(&[1 << 20; 21], 20 << 20, 10 << 20), 11);
        // count limit: 601 images -> one quantum of 20
        assert_eq!(offload_count(&[1; 601], u64::MAX, 1 << 20), 20);
    }

    #[test]
    fn screenshots_offload_in_batches_and_keep_the_prefix_between_batches() {
        let mut a = agent();
        a.cfg.image_budget = 2 << 20;
        let shot = || Part::Image(llm::Image { media_type: "image/png".into(), data: "A".repeat(170_000) });
        a.history.push(Msg::User(vec!["go".into()]));
        let mut drops = Vec::new();
        let mut prev = String::new();
        let mut prefix_breaks = 0;
        for step in 0..40 {
            a.history.push(Msg::Assistant(vec![Block::ToolCall { id: format!("t{}", step), name: "x".into(), args: "{}".into() }]));
            a.history.push(Msg::Tool { id: format!("t{}", step), content: "shot".into(), is_error: false, parts: vec![Part::Text("shot".into()), shot()] });
            let mut ev = Vec::new();
            a.offload_images(&mut |e| ev.push(e));
            let abort = AtomicBool::new(false);
            let body = llm::body_messages(&a.request(&a.history, 10, false, &abort)).get("messages").unwrap().to_string();
            if !prev.is_empty() && !body.starts_with(&prev[..prev.len() - 1]) {
                prefix_breaks += 1;
            }
            prev = body;
            if let Some(e) = ev.first() {
                drops.push((step, e.num("images").unwrap() as usize));
            }
            let kept: u64 = a.history.iter().map(|m| if let Msg::Tool { parts, .. } = m { parts.iter().map(|p| if let Part::Image(i) = p { i.data.len() as u64 } else { 0 }).sum() } else { 0 }).sum();
            assert!(kept <= 2 << 20, "step {} keeps {} bytes", step, kept);
        }
        // 40 screenshots of 170 KB under 2 MiB: a batch of 7 every ~7 steps, never one per step
        assert!(drops.len() >= 4 && drops.len() <= 6, "{:?}", drops);
        assert!(drops.iter().all(|d| d.1 >= 6), "{:?}", drops);
        assert_eq!(prefix_breaks, drops.len(), "the prefix changes only on a batch");
        // placeholder names the saved read-only copy
        let Msg::Tool { parts, .. } = &a.history[2] else { panic!() };
        let Part::Text(t) = &parts[1] else { panic!("first screenshot not offloaded") };
        assert!(t.starts_with("[image omitted to fit request image limits; sha256:"), "{}", t);
    }

    #[test]
    fn user_image_placeholder_from_handle() {
        let h = "Image \"a.png\" (sha256:abc); request preview 10x20px. Normalized copy (read-only; may be resized or re-encoded): \"/p/abc\" (10x20px, image/png). Source dimensions, format, and byte size may differ. Copy to a writable path ending in .png before editing.";
        assert_eq!(
            offloaded_user_image(Some(h), "QUJD"),
            "[image omitted to fit request image limits; \"a.png\" (sha256:abc). Normalized copy (read-only; may be resized or re-encoded): \"/p/abc\" (10x20px, image/png). Source dimensions, format, and byte size may differ. Copy to a writable path ending in .png before editing.]"
        );
    }

    #[test]
    fn tools_and_system_prompt_match_dsh_capture() {
        let cap = Json::parse(include_str!("../ref/dsh-capture/req01.json")).unwrap();
        let ctools = cap.get("tools").unwrap().as_arr().unwrap();
        let find = |n: &str| ctools.iter().find(|t| t.str("name") == Some(n)).unwrap().clone();
        let ours = tools::defs();
        let names: Vec<&str> = ours.iter().map(|t| t.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "tools sorted by code unit");
        for t in &ours {
            let c = find(&t.name);
            let mut schema = c.get("input_schema").unwrap().clone();
            let mut desc = c.str("description").unwrap().to_string();
            // no sandbox/approval in this agent: those parameters and the bash sandbox sentence are dropped
            if let Json::Obj(m) = &mut schema {
                for (k, v) in m.iter_mut() {
                    if k == "properties" {
                        if let Json::Obj(p) = v {
                            p.retain(|(k, _)| k != "sandbox_permissions" && k != "justification");
                        }
                    }
                }
            }
            if t.name == "bash" {
                desc = desc.replace(" Commands may run under a file sandbox; a blocked file operation is reported as `[sandbox: file access denied under <mode> mode]`, a policy denial: do not retry another way.", "");
            }
            assert_eq!(t.description, desc, "{}", t.name);
            assert_eq!(t.schema.to_string(), schema.to_string(), "{}", t.name);
        }
        // system prompt: each of our paragraphs is dsh's, in dsh's order
        let dsh: Vec<&str> = cap.str("system").unwrap().split("\n\n").collect();
        let a = agent();
        let mut at = 0;
        for p in a.system.split("\n\n") {
            let i = dsh[at..].iter().position(|d| *d == p).unwrap_or_else(|| panic!("paragraph not in dsh: {}", p));
            at += i + 1;
        }
        assert!(a.system.contains("Track every background job id you start."));
    }
}
