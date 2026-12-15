//! The agent loop. Each step claims the inbox (each message its own user content), sends the
//! request, records the model's content, runs its function calls in order and records each
//! response — `Created At: <local>\nCompleted At: <local>\n<body>` on success, `Encountered
//! error in tool execution: <msg>` on failure — until a step has no call. `/compact` and a
//! prompt over `compact_at` tokens run agy's checkpoint request and replace the history with a
//! compacted-history message.

use crate::prompt::{self, Vars};
use crate::sub::{Hub, TypeDef};
use crate::tools::{self, Env};
use crate::{Cfg, Inbox};
use mh_core::json::Json;
use mh_core::msg::{Block, Image, Msg, Part, ToolDef, Usage, ABORTED};
use mh_core::provider::{Ev, Provider, Purpose, Req};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub enum Input {
    User { text: String, images: Vec<Image> },
    /// Inbox messages only.
    Wake,
}

pub struct Agent {
    pub cfg: Arc<Cfg>,
    pub hub: Arc<Hub>,
    pub id: String,
    /// Root: no `agent` tag on events, announces the model on its first message.
    pub root: bool,
    pub llm: Arc<dyn Provider>,
    pub effort: String,
    pub system: String,
    pub tools: Vec<ToolDef>,
    pub history: Vec<Msg>,
    pub inbox: Arc<Inbox>,
    pub cwd: PathBuf,
    pub totals: Usage,
    last_prompt: u64,
    announced: bool,
}

fn write_tools(n: &str) -> bool {
    matches!(n, "write_file" | "edit_file" | "run_command" | "manage_task")
}
fn mcp_tools(n: &str) -> bool {
    matches!(n, "call_mcp_tool" | "list_resources" | "read_resource")
}
fn sub_tools(n: &str) -> bool {
    matches!(n, "invoke_subagent" | "define_subagent" | "manage_subagents")
}

impl Agent {
    fn render(cfg: &Cfg, id: &str) -> String {
        let wd = cfg.workdir.to_string_lossy().into_owned();
        prompt::render_system(&Vars { os: prompt::os_name().into(), workspaces: vec![wd.clone()], cwd: wd, app_data_dir: cfg.app_data_dir.to_string_lossy().into_owned(), conversation_id: id.into(), skills: cfg.skills.clone(), mcp: cfg.mcp_listing() })
    }

    fn mcp_admitted(cfg: &Cfg, n: &str) -> bool {
        !mcp_tools(n) || !cfg.mcp.list.is_empty()
    }

    pub fn root(cfg: Arc<Cfg>, hub: Arc<Hub>, id: &str) -> Agent {
        let inbox = Inbox::new();
        hub.register(id, inbox.clone());
        let c = cfg.clone();
        let tools = prompt::tool_defs(&|n| Self::mcp_admitted(&c, n));
        Agent { system: Self::render(&cfg, id), llm: cfg.llm.clone(), effort: cfg.effort.clone(), cwd: cfg.workdir.clone(), cfg, hub, id: id.into(), root: true, tools, history: Vec::new(), inbox, totals: Usage::default(), last_prompt: 0, announced: false }
    }

    /// A subagent: `kind` None is `self` (the parent's prompt and tools).
    pub fn child(cfg: Arc<Cfg>, hub: Arc<Hub>, id: &str, inbox: Arc<Inbox>, kind: Option<&TypeDef>, llm: Option<Arc<dyn Provider>>) -> Agent {
        let c = cfg.clone();
        let (system, tools) = match kind {
            None => (Self::render(&cfg, id), prompt::tool_defs(&|n| Self::mcp_admitted(&c, n))),
            Some(t) => {
                let t2 = t.clone();
                (t.system.clone(), prompt::tool_defs(&|n| matches!(n, "read_file" | "send_message") || (t2.write && write_tools(n)) || (t2.mcp && mcp_tools(n) && Self::mcp_admitted(&c, n)) || (t2.sub && sub_tools(n))))
            }
        };
        Agent { system, tools, llm: llm.unwrap_or_else(|| cfg.llm.clone()), effort: cfg.effort.clone(), cwd: cfg.workdir.clone(), cfg, hub, id: id.into(), root: false, history: Vec::new(), inbox, totals: Usage::default(), last_prompt: 0, announced: true }
    }

    /// Resume a conversation.
    pub fn restore(&mut self, h: Vec<Msg>) {
        self.announced = self.announced || !h.is_empty();
        self.history = h;
    }

    /// The text of the last model content (a subagent's report).
    pub fn last_text(&self) -> String {
        for m in self.history.iter().rev() {
            if let Msg::Assistant(bs) = m {
                let t: String = bs.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.as_str()) } else { None }).collect();
                if !t.is_empty() {
                    return t;
                }
            }
        }
        String::new()
    }

    pub fn turn(&mut self, input: Input, abort: &AtomicBool, on: &mut dyn FnMut(Json)) -> Result<(), String> {
        if let Input::User { text, images } = input {
            if text.trim() == "/compact" && images.is_empty() {
                self.history.push(Msg::User(vec![prompt::user_request("/compact", &prompt::local_now(), None)]));
                return self.compact(true, abort, on);
            }
            let model = if self.announced {
                None
            } else {
                self.announced = true;
                Some(prompt::model_display(self.llm.model(), &self.effort))
            };
            let t = prompt::user_request(&text, &prompt::local_now(), model.as_deref());
            if images.is_empty() {
                self.history.push(Msg::User(vec![t]));
            } else {
                let mut ps = vec![Part::Text(t)];
                ps.extend(images.into_iter().map(Part::Image));
                self.history.push(Msg::UserParts(ps));
            }
        }
        self.run(abort, on)
    }

    fn request(&mut self, purpose: Purpose, msgs: &[Msg], abort: &AtomicBool, on: &mut dyn FnMut(Json)) -> Result<Vec<Block>, String> {
        let r = Req { system: &self.system, messages: msgs, tools: &self.tools, max_tokens: 0, effort: &self.effort, session: &self.id, purpose, abort };
        let mut cur = String::new();
        let reply = self.llm.stream(&r, &mut |e| match e {
            Ev::Text(d) => on(Json::obj().with("t", "text").with("d", d)),
            Ev::Reasoning(d) => on(Json::obj().with("t", "reasoning").with("d", d)),
            Ev::ToolStart { id, name } => {
                cur = id.to_string();
                on(Json::obj().with("t", "tool_start").with("id", id).with("name", name))
            }
            Ev::ToolArgs(d) => on(Json::obj().with("t", "tool_args").with("id", cur.as_str()).with("d", d)),
            Ev::Retry { attempt, max, delay_ms, reason } => on(Json::obj().with("t", "retry").with("attempt", attempt as u64).with("max", max as u64).with("delay_ms", delay_ms).with("reason", reason)),
        })?;
        let u = reply.usage;
        self.totals.prompt += u.prompt;
        self.totals.cache_hit += u.cache_hit;
        self.totals.output += u.output;
        self.last_prompt = u.prompt;
        on(Json::obj().with("t", "usage").with("prompt", u.prompt).with("cache_hit", u.cache_hit).with("output", u.output));
        Ok(reply.blocks)
    }

    fn run(&mut self, abort: &AtomicBool, on: &mut dyn FnMut(Json)) -> Result<(), String> {
        loop {
            for m in self.inbox.take() {
                self.history.push(Msg::User(vec![m]));
            }
            if abort.load(Ordering::Relaxed) {
                return Err(ABORTED.into());
            }
            if self.cfg.compact_at > 0 && self.last_prompt > self.cfg.compact_at {
                self.compact(false, abort, on)?;
            }
            let msgs = std::mem::take(&mut self.history);
            let r = self.request(Purpose::Step, &msgs, abort, on);
            self.history = msgs;
            let blocks = r?;
            let calls: Vec<(String, String, String)> = blocks.iter().filter_map(|b| if let Block::ToolCall { id, name, args } = b { Some((id.clone(), name.clone(), args.clone())) } else { None }).collect();
            self.history.push(Msg::Assistant(blocks));
            if calls.is_empty() {
                return Ok(());
            }
            for (id, name, args) in calls {
                on(Json::obj().with("t", "tool_call").with("id", id.as_str()).with("name", name.as_str()).with("args", args.as_str()));
                let a = match Json::parse(&args) {
                    Ok(j @ Json::Obj(_)) => j,
                    _ => Json::obj(),
                };
                let t0 = prompt::local_now();
                let r = if abort.load(Ordering::Relaxed) {
                    Err(ABORTED.to_string())
                } else if !self.tools.iter().any(|t| t.name == name) {
                    Err(format!("tool {} is not available", name))
                } else {
                    let env = Env { cfg: &self.cfg, hub: &self.hub, agent: &self.id, inbox: &self.inbox, cwd: &self.cwd, abort };
                    tools::run(&env, &name, &a)
                };
                let (content, is_error) = match r {
                    Ok(b) => (format!("Created At: {}\nCompleted At: {}\n{}", t0, prompt::local_now(), b), false),
                    Err(e) => (format!("Encountered error in tool execution: {}", e), true),
                };
                on(Json::obj().with("t", "tool_result").with("id", id.as_str()).with("content", content.as_str()).with("is_error", is_error));
                self.history.push(Msg::Tool { id, content, is_error, parts: Vec::new() });
            }
        }
    }

    /// agy's checkpoint: the history plus the checkpoint prompt (`maxOutputTokens` 32768, same
    /// system and tools); the summary replaces the history. The compacted form follows agy's
    /// `<COMPACTED_HISTORY>` strings (its exact layout was not captured).
    pub fn compact(&mut self, on_demand: bool, abort: &AtomicBool, on: &mut dyn FnMut(Json)) -> Result<(), String> {
        let mut msgs = self.history.clone();
        msgs.push(Msg::User(vec![prompt::checkpoint_prompt(on_demand)]));
        let blocks = self.request(Purpose::Compaction, &msgs, abort, on)?;
        let summary: String = blocks.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.as_str()) } else { None }).collect();
        if summary.trim().is_empty() {
            return Err("checkpoint request returned no summary".into());
        }
        let user_text = |m: &Msg| -> Option<String> {
            match m {
                Msg::User(t) => Some(t.join("\n")),
                Msg::UserParts(ps) => Some(ps.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect::<Vec<_>>().join("\n")),
                _ => None,
            }
        };
        let users: Vec<String> = self.history.iter().filter_map(user_text).filter(|t| t.starts_with("<USER_REQUEST>") || t.starts_with("<COMPACTED_HISTORY>")).collect();
        let first = users.first().cloned().unwrap_or_default();
        let mut steps = 0;
        let mut log = Vec::new();
        for m in &self.history {
            if let Msg::Assistant(bs) = m {
                steps += 1;
                for b in bs {
                    if let Block::ToolCall { name, args, .. } = b {
                        let mut a: String = args.chars().take(200).collect();
                        if a.len() < args.len() {
                            a.push('…');
                        }
                        log.push(format!("- STEP_{}: {} {}", steps, name, a));
                    }
                }
            }
        }
        let mut s = format!("<COMPACTED_HISTORY>\n{}\n\n# Initial User Request\n{}\n\n# Checkpoint Summary\n{}\n", prompt::COMPACTED_HEAD.replace("%d", &steps.to_string()), first, summary.trim_end());
        if users.len() > 1 {
            s.push_str("\n# User Messages\n");
            for u in &users[1..] {
                s.push_str(u);
                s.push('\n');
            }
        }
        if !log.is_empty() {
            s.push_str("\n# Action Log\n");
            s.push_str(&log.join("\n"));
            s.push('\n');
        }
        if let Some(t) = self.hub.tasks.table(&self.id) {
            s.push('\n');
            s.push_str(prompt::RUNNING_TASKS_HEAD);
            s.push_str(&t);
        }
        s.push_str("</COMPACTED_HISTORY>");
        let shadowed = self.history.len();
        self.history = vec![Msg::User(vec![s])];
        let prompt_tokens = self.last_prompt;
        self.last_prompt = 0;
        on(Json::obj().with("t", "compaction").with("shadowed", shadowed).with("prompt", prompt_tokens).with("cache_hit", 0u64));
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use mh_core::msg::{Reply, Stop};

    pub struct Dummy;
    impl Provider for Dummy {
        fn model(&self) -> &str {
            "gemini-4-neon"
        }
        fn stream(&self, _r: &Req, _on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
            Ok(Reply { blocks: vec![Block::Text("ok".into())], stop: Stop::End, usage: Usage::default() })
        }
    }

    /// Replays scripted replies and keeps each request's messages.
    pub struct Script {
        pub replies: std::sync::Mutex<Vec<Vec<Block>>>,
        pub seen: std::sync::Mutex<Vec<(Purpose, usize, String)>>,
    }
    impl Provider for Script {
        fn model(&self) -> &str {
            "gemini-4-neon"
        }
        fn stream(&self, r: &Req, _on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
            let last = match r.messages.last() {
                Some(Msg::User(t)) => t.join(""),
                Some(Msg::Tool { content, .. }) => content.clone(),
                _ => String::new(),
            };
            self.seen.lock().unwrap().push((r.purpose, r.messages.len(), last));
            let mut v = self.replies.lock().unwrap();
            let b = if v.is_empty() { vec![Block::Text("done".into())] } else { v.remove(0) };
            Ok(Reply { blocks: b, stop: Stop::End, usage: Usage { prompt: 10, cache_hit: 0, output: 1 } })
        }
    }

    fn setup(replies: Vec<Vec<Block>>) -> (Agent, Arc<Script>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mh-agy-a-{:x}", mh_core::util::rand64()));
        std::fs::create_dir_all(&dir).unwrap();
        let llm = Arc::new(Script { replies: std::sync::Mutex::new(replies), seen: Default::default() });
        let cfg = Arc::new(Cfg::new(llm.clone(), dir.clone(), dir.join("app")));
        let hub = Hub::new(cfg.clone(), false);
        (Agent::root(cfg, hub, "conv"), llm, dir)
    }

    #[test]
    fn loop_wraps_and_stamps() {
        let (mut a, llm, dir) = setup(vec![vec![Block::ToolCall { id: "c1".into(), name: "read_file".into(), args: "{\"Path\":\"x.txt\"}".into() }]]);
        a.turn(Input::User { text: "hi".into(), images: vec![] }, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let seen = llm.seen.lock().unwrap();
        assert!(seen[0].2.starts_with("<USER_REQUEST>\nhi\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: "));
        assert!(seen[0].2.contains("from None to Gemini 4 Neon (Medium)."));
        assert_eq!(seen[1].2, "Encountered error in tool execution: file does not exist");
        assert_eq!(a.history.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_replaces_history() {
        let (mut a, llm, dir) = setup(vec![vec![Block::Text("answer".into())], vec![Block::Text("<summary>S</summary>".into())]]);
        let ab = AtomicBool::new(false);
        a.turn(Input::User { text: "task".into(), images: vec![] }, &ab, &mut |_| {}).unwrap();
        a.turn(Input::User { text: "/compact".into(), images: vec![] }, &ab, &mut |_| {}).unwrap();
        let seen = llm.seen.lock().unwrap();
        assert_eq!(seen[1].0, Purpose::Compaction);
        assert_eq!(seen[1].1, 4);
        assert!(seen[1].2.ends_with("ON-DEMAND COMPACTION:\nThe user triggered this compaction. Follow any instructions in their latest message, if present."));
        match &a.history[..] {
            [Msg::User(t)] => assert!(t[0].starts_with("<COMPACTED_HISTORY>\nSteps up to STEP_1 were compacted") && t[0].contains("<summary>S</summary>")),
            _ => panic!("history not compacted"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
