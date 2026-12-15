//! The agent loop: gemini-cli's non-interactive run (`nonInteractiveCli.ts` + `client.ts` +
//! `turn.ts`) reduced to what a headless harness needs.
//!
//! One `turn(prompt)`: the first turn of a session sends the session context and the prompt as two
//! text parts of one user content (`getInitialChatHistory` + the prompt). Then, step by step: maybe
//! compress the history, stream one request, record the model turn, run its function calls in
//! order and send all their results back as one user content; the turn ends on a model turn
//! without function calls.

use crate::{compress, context, prompt, tools};
use mh_core::json::Json;
use mh_core::msg::{Block, Msg, Stop, ToolDef, Usage};
use mh_core::provider::{Ev, Provider, Purpose, Req};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Config {
    pub workdir: PathBuf,
    /// "off" | "low" | "high" | "max" (mapped to Gemini's thinking level by the provider).
    pub effort: String,
    /// The model's input token limit (gemini-cli `tokenLimit`: 1,048,576 for Gemini models).
    pub context_window: u64,
    /// gemini-cli's home (`~/.gemini`): GEMINI.md and the project temp dir live there.
    pub gemini_home: PathBuf,
    /// Stop after this many model requests in one turn (gemini-cli `MAX_TURNS` = 100).
    pub max_steps: u32,
}

impl Default for Config {
    fn default() -> Config {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Config { workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")), effort: "high".into(), context_window: 1_048_576, gemini_home: home.join(".gemini"), max_steps: 100 }
    }
}

pub struct Agent {
    pub cfg: Config,
    pub llm: Arc<dyn Provider>,
    pub session: String,
    pub system: String,
    pub tools: Vec<ToolDef>,
    pub history: Vec<Msg>,
    pub totals: Usage,
    /// Prompt tokens of the last request (gemini-cli `lastPromptTokenCount`).
    pub last_prompt_tokens: u64,
    /// gemini-cli `hasFailedCompressionAttempt`: a compression that would have grown the history
    /// is not retried.
    pub compress_failed: bool,
    pub ctx: tools::Ctx,
}

pub fn new_session_id() -> String {
    let r = mh_core::util::rand64();
    let t = mh_core::util::now_ms();
    format!("{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}", (t >> 16) as u32, (t & 0xffff) as u16, (r >> 52) & 0xfff, ((r >> 36) & 0x3fff) | 0x8000, r & 0xffff_ffff_ffff)
}

impl Agent {
    pub fn new(cfg: Config, llm: Arc<dyn Provider>, session: &str) -> Agent {
        let env = prompt::Env::detect(&cfg.workdir, &cfg.gemini_home);
        let system = prompt::system_prompt(&env);
        #[allow(unused_mut)]
        let mut ctx = tools::Ctx::new(&cfg.workdir, &cfg.gemini_home, session);
        #[allow(unused_mut)]
        let mut tools = tools::declarations();
        // MCP tools (the host's servers: Cua Driver) follow the built-in ones (`sortTools`)
        #[cfg(feature = "mcp")]
        {
            ctx.mcp = mh_mcp::session("off", None, Vec::new());
            tools.extend(crate::mcp::declarations(&ctx.mcp));
        }
        Agent { cfg, llm, session: session.into(), system, tools, history: Vec::new(), totals: Usage::default(), last_prompt_tokens: 0, compress_failed: false, ctx }
    }

    /// One user turn, run to completion. `emit` gets the internal events (`mh_core::event`).
    pub fn turn(&mut self, user: &str, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) -> Result<(), String> {
        let mut parts = Vec::new();
        if self.history.is_empty() {
            parts.push(context::session_context(&self.cfg.workdir, &self.cfg.gemini_home));
        }
        parts.push(user.to_string());
        self.history.push(Msg::User(parts));
        for _ in 0..self.cfg.max_steps {
            if abort.load(Ordering::Relaxed) {
                return Err(mh_core::msg::ABORTED.into());
            }
            self.maybe_compress(abort, emit);
            // config.getTruncateToolOutputThreshold(): min(4 x remaining tokens, 40,000) chars.
            let remaining = self.cfg.context_window.saturating_sub(self.last_prompt_tokens);
            self.ctx.shell_threshold.set((remaining.saturating_mul(4)).min(tools::SHELL_THRESHOLD as u64) as usize);
            let reply = {
                let r = Req { system: &self.system, messages: &self.history, tools: &self.tools, max_tokens: 0, effort: &self.cfg.effort, session: &self.session, purpose: Purpose::Step, abort };
                let mut cur_tool = String::new();
                self.llm.stream(&r, &mut |e| match e {
                    Ev::Text(t) => emit(Json::obj().with("t", "text").with("d", t)),
                    Ev::Reasoning(t) => emit(Json::obj().with("t", "reasoning").with("d", t)),
                    Ev::ToolStart { id, name } => {
                        cur_tool = id.to_string();
                        emit(Json::obj().with("t", "tool_start").with("id", id).with("name", name))
                    }
                    Ev::ToolArgs(a) => emit(Json::obj().with("t", "tool_args").with("id", cur_tool.as_str()).with("d", a)),
                    Ev::Retry { attempt, max, delay_ms, reason } => emit(Json::obj().with("t", "retry").with("attempt", attempt as u64).with("max", max as u64).with("delay_ms", delay_ms).with("reason", reason)),
                })?
            };
            let u = &reply.usage;
            self.totals.prompt += u.prompt;
            self.totals.cache_hit += u.cache_hit;
            self.totals.output += u.output;
            self.last_prompt_tokens = u.prompt;
            emit(Json::obj().with("t", "usage").with("prompt", u.prompt).with("cache_hit", u.cache_hit).with("output", u.output));
            let calls: Vec<(String, String, String)> = reply.blocks.iter().filter_map(|b| if let Block::ToolCall { id, name, args } = b { Some((id.clone(), name.clone(), args.clone())) } else { None }).collect();
            self.history.push(Msg::Assistant(reply.blocks));
            if calls.is_empty() {
                if reply.stop == Stop::MaxTokens {
                    emit(Json::obj().with("t", "notice").with("text", "Response truncated due to token limits."));
                }
                return Ok(());
            }
            // gemini-cli schedules independent calls in parallel; results go back in call order either
            // way. We run them in order (see UPSTREAM.md).
            for (id, name, args) in calls {
                emit(Json::obj().with("t", "tool_call").with("id", id.as_str()).with("name", name.as_str()).with("args", args.as_str()));
                let out = if abort.load(Ordering::Relaxed) { tools::Out::err("Tool call cancelled by user.") } else { tools::run(&self.ctx, &self.tools, &name, &args, &id, abort) };
                emit(Json::obj().with("t", "tool_result").with("id", id.as_str()).with("content", out.text.as_str()).with("is_error", out.is_error));
                self.history.push(Msg::Tool { id, content: out.text, is_error: out.is_error, parts: out.parts });
            }
        }
        Err(format!("Reached the maximum number of model requests per turn ({}).", self.cfg.max_steps))
    }

    fn maybe_compress(&mut self, abort: &AtomicBool, emit: &mut dyn FnMut(Json)) {
        if !compress::should_compress(self.last_prompt_tokens, self.cfg.context_window) {
            return;
        }
        match compress::compress(self, abort) {
            Ok(Some(info)) => {
                self.last_prompt_tokens = info.new_tokens;
                emit(Json::obj().with("t", "compaction").with("shadowed", info.dropped as u64).with("prompt", info.original_tokens).with("cache_hit", 0u64));
            }
            Ok(None) => {}
            Err(e) => emit(Json::obj().with("t", "error").with("msg", format!("Chat compression failed: {}", e))),
        }
    }
}
