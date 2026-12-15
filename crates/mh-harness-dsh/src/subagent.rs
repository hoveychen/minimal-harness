//! Subagents, mirroring dsh 0.2.1-rc.2 (dsh-subagent, dsh-subagent-spawn-in-process,
//! dsh-subagent-fork-in-process, dsh-tool-subagent, dsh-tool-subagent-control) as dsh-base
//! configures them: `subagent` (spawn: fresh history) and `subagent_fork` (seeded with the
//! caller's completed turns), both continuable; `send_message`, `interrupt_agent`,
//! `list_agents`. maxDepth 1, at most 8 active children per delegation tree.
//!
//! - A child is a full agent with the parent's system prompt, tools and model; its id is a
//!   random UUID, also its session-id header. Its first user message is the prompt plus dsh's
//!   return guidance naming the parent; its runtime context adds the delegation-depth lines.
//! - When a child's turn ends, the parent's inbox gets dsh's settlement notice (summary line,
//!   then `Its closing message:` + the final text blocks, or `It left no closing message.`).
//!   Adjacent-agent messages arrive as `Agent <id> sent a message: ` + the text. A busy agent
//!   claims inbox messages before its next step; an idle one starts a turn with them.
//! - Children keep running when the parent's turn ends or is stopped; `run` mode waits for
//!   them before exiting.

use crate::agent::{rand64, Agent};
use crate::config::Config;
use crate::json::Json;
use crate::llm::{self, Block, Msg, Stop};
use crate::tools::jobs::Jobs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub const MAX_DEPTH: u32 = 1;
pub const MAX_ACTIVE: usize = 8;
const MAX_DIAGNOSTIC_BYTES: usize = 4096;
const DIAGNOSTIC_TRUNCATION_SUFFIX: &str = "\n[diagnostic truncated]";

/// Receives the UI events of every agent in the tree (descendants' events carry `agent`).
pub type Sink = Arc<dyn Fn(Json) + Send + Sync>;

/// One delegation tree: a root agent and every agent below it.
pub struct Tree {
    nodes: Mutex<Vec<Arc<Node>>>,
    sink: Mutex<Option<Sink>>,
    /// Children between going idle and delivering their settlement.
    settling: std::sync::atomic::AtomicUsize,
}

/// A child agent and its run state.
pub struct Node {
    pub id: String,
    pub parent: String,
    pub depth: u32,
    pub label: String,
    pub fork: bool,
    inbox: Arc<Jobs>,
    parent_inbox: Arc<Jobs>,
    agent: Mutex<Agent>,
    busy: AtomicBool,
    abort: Arc<AtomicBool>,
    tree: Weak<Tree>,
}

/// An agent's place in its tree (in `tools::Ctx`).
pub struct Link {
    pub id: String,
    pub depth: u32,
    pub tree: Weak<Tree>,
    /// This agent's inbox, handed to its children as their parent's.
    pub inbox: Arc<Jobs>,
    /// (parent id, parent inbox) for a child.
    pub parent: Option<(String, Arc<Jobs>)>,
}

impl Tree {
    pub fn new() -> Arc<Tree> {
        Arc::new(Tree { nodes: Mutex::new(Vec::new()), sink: Mutex::new(None), settling: Default::default() })
    }

    pub fn set_sink(&self, s: Sink) {
        *self.sink.lock().unwrap() = Some(s);
    }

    /// Attach a root agent (depth 0) to this tree.
    pub fn attach_root(self: &Arc<Self>, agent: &mut Agent) {
        let inbox = agent.ctx.jobs.clone();
        agent.ctx.sub = Some(Arc::new(Link { id: agent.client.session_id.clone(), depth: 0, tree: Arc::downgrade(self), inbox, parent: None }));
    }

    pub fn nodes(&self) -> Vec<Arc<Node>> {
        self.nodes.lock().unwrap().clone()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Node>> {
        self.nodes.lock().unwrap().iter().find(|n| n.id == id).cloned()
    }

    /// Any descendant still working?
    pub fn any_running(&self) -> bool {
        self.settling.load(Ordering::SeqCst) > 0 || self.nodes.lock().unwrap().iter().any(|n| n.busy.load(Ordering::SeqCst))
    }

    fn active(&self) -> usize {
        self.nodes.lock().unwrap().iter().filter(|n| n.busy.load(Ordering::SeqCst)).count()
    }

    fn emit(&self, e: Json) {
        let s = self.sink.lock().unwrap().clone();
        if let Some(s) = s {
            s(e)
        }
    }

    /// Stop every descendant and its jobs (owner teardown).
    pub fn teardown(&self) {
        for n in self.nodes() {
            n.abort.store(true, Ordering::Relaxed);
            n.inbox.teardown();
        }
    }

    /// Children listing for the UI.
    pub fn to_json(&self) -> Json {
        Json::Arr(
            self.nodes()
                .iter()
                .map(|n| Json::obj().with("id", n.id.as_str()).with("parent", n.parent.as_str()).with("label", n.label.as_str()).with("fork", n.fork).with("status", n.status()))
                .collect(),
        )
    }
}

impl Node {
    pub fn status(&self) -> &'static str {
        if self.busy.load(Ordering::SeqCst) {
            "running"
        } else {
            "inactive"
        }
    }

    pub fn interrupt(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }

    fn sink(&self) -> impl Fn(Json) + '_ {
        move |mut e: Json| {
            if let Some(t) = self.tree.upgrade() {
                e.set("agent", self.id.as_str());
                t.emit(e);
            }
        }
    }

    /// Run activations until the inbox is empty; `busy` is held by the caller.
    fn spawn_run(self: &Arc<Self>, first: Option<Msg>) {
        let me = self.clone();
        std::thread::spawn(move || {
            let mut first = first;
            loop {
                me.sink()(Json::obj().with("t", "busy").with("on", true));
                let abort = me.abort.clone();
                let (r, settlement) = {
                    let mut a = me.agent.lock().unwrap();
                    let start = a.history.len();
                    let sink = me.sink();
                    let r = match first.take() {
                        Some(m) => a.turn_with(m, &abort, &mut |e| sink(e)),
                        None => a.wake(&abort, &mut |e| sink(e)),
                    };
                    let ran = a.history.len() > start || r.is_err();
                    (r.clone(), if ran { Some(settlement_message(&me.id, &a.history[start.min(a.history.len())..], a.last_stop, &r)) } else { None })
                };
                if let Err(e) = &r {
                    me.sink()(Json::obj().with("t", "error").with("msg", e.as_str()));
                }
                me.abort.store(false, Ordering::Relaxed);
                if settlement.is_some() {
                    // dsh disposes a settled child's Agent: its background jobs are cancelled
                    // without notices (a later send_message restores the conversation)
                    me.inbox.teardown();
                }
                let tree = me.tree.upgrade();
                if let Some(t) = &tree {
                    t.settling.fetch_add(1, Ordering::SeqCst);
                }
                me.busy.store(false, Ordering::SeqCst);
                me.sink()(Json::obj().with("t", "busy").with("on", false));
                if let Some(s) = settlement {
                    me.parent_inbox.push_message(s);
                }
                if let Some(t) = &tree {
                    t.settling.fetch_sub(1, Ordering::SeqCst);
                }
                if me.inbox.has_notices() && !me.busy.swap(true, Ordering::SeqCst) {
                    continue;
                }
                break;
            }
        });
    }
}

/// dsh `settlementSummary` + `createSettlementMessage` (continuable children).
pub fn settlement_message(child: &str, activation: &[Msg], stop: Option<Stop>, r: &Result<(), String>) -> Vec<String> {
    let subject = format!("Background subagent {}", child);
    let summary = match r {
        Ok(()) if stop == Some(Stop::MaxTokens) => format!("{} ran out of room before it finished.", subject),
        Ok(()) => format!("{} finished and will do no further work unless you send it more.", subject),
        Err(e) if e == llm::ABORTED => format!("{} was stopped before it finished.", subject),
        Err(_) => format!("{} failed before it finished.", subject),
    };
    // the activation's output: the text blocks of its final assistant message
    let closing: Vec<String> = match r {
        Ok(()) => activation
            .iter()
            .rev()
            .find_map(|m| if let Msg::Assistant(bs) = m { Some(bs) } else { None })
            .map(|bs| bs.iter().filter_map(|b| if let Block::Text(t) = b { Some(t.clone()) } else { None }).filter(|t| !t.is_empty()).collect())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let mut out = vec![summary];
    if closing.is_empty() {
        out.push("It left no closing message.".into());
    } else {
        out.push("Its closing message:".into());
        out.extend(closing);
    }
    if let Err(e) = r {
        if e != llm::ABORTED {
            out.push(limit_diagnostic(e));
        }
    }
    out
}

fn limit_diagnostic(d: &str) -> String {
    if d.len() <= MAX_DIAGNOSTIC_BYTES {
        return d.to_string();
    }
    let mut n = MAX_DIAGNOSTIC_BYTES - DIAGNOSTIC_TRUNCATION_SUFFIX.len();
    while !d.is_char_boundary(n) {
        n -= 1;
    }
    format!("{}{}", &d[..n], DIAGNOSTIC_TRUNCATION_SUFFIX)
}

/// dsh `withContinuableReturnGuidance`.
pub fn return_guidance(parent: &str) -> String {
    let p = Json::Str(parent.to_string()).to_string();
    format!("Your parent agent id is {}. Before you finish, send your result to that agent with send_message({{ agent_id: {}, message: \"<self-contained result>\" }}). The parent shares your workspace but does not automatically receive your transcript, tool output, or reasoning. Send earlier messages as well when a finding changes what the parent should do next; sending a message does not end your turn.", p, p)
}

/// dsh `createAgentMessage`.
pub fn agent_message(sender: &str, text: &str) -> Vec<String> {
    vec![format!("Agent {} sent a message: ", sender), text.to_string()]
}

/// The delegation-depth lines of the runtime context (dsh `tool:<name>:depth`, order 120;
/// `subagent` sorts before `subagent_fork`).
pub fn depth_context(depth: u32) -> Vec<String> {
    if depth < MAX_DEPTH {
        return Vec::new();
    }
    ["subagent", "subagent_fork"]
        .iter()
        .map(|t| format!("Delegation depth for `{t}`: current {}, maximum {}, remaining levels 0. Do not call `{t}` at this depth; carry out the work directly.", depth, MAX_DEPTH, t = t))
        .collect()
}

pub fn uuid4() -> String {
    let (a, b) = (rand64(), rand64());
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        0x8000 | ((b >> 48) & 0x3fff),
        b & 0xffff_ffff_ffff
    )
}

fn link_of(ctx: &crate::tools::Ctx, tool: &str) -> Result<Arc<Link>, String> {
    ctx.sub.clone().ok_or_else(|| format!("{} requires a calling agent (exec.agent was undefined)", tool))
}

/// `subagent` / `subagent_fork`: start a child and return its id at once. `seed` is the
/// caller's system prompt head and completed turns (fork only).
pub fn delegate(ctx: &crate::tools::Ctx, cfg: &Config, seed: (&str, &[Msg]), fork: bool, args: &Json) -> Result<String, String> {
    let link = link_of(ctx, "subagent tool")?;
    let tree = link.tree.upgrade().ok_or("subagent tool requires a calling agent (exec.agent was undefined)")?;
    let depth = link.depth + 1;
    if depth > MAX_DEPTH {
        return Err(format!("subagent depth {} exceeds maxDepth {}", depth, MAX_DEPTH));
    }
    if tree.active() >= MAX_ACTIVE {
        return Err(format!("subagent limit reached (active child limit: {}); wait for an existing child to finish or complete this work with the current agents", MAX_ACTIVE));
    }
    let mut ccfg = cfg.clone();
    if let Some(cwd) = args.str("cwd") {
        let d = ctx.resolve(cwd);
        if !d.is_dir() {
            return Err(format!("working directory does not exist or is not a directory: {}", d.display()));
        }
        ccfg.workdir = d;
    } else {
        ccfg.workdir = ctx.cwd();
    }
    ccfg.dump_requests = cfg.dump_requests.clone();
    let id = uuid4();
    let label = args.str("description").unwrap_or("").to_string();
    let prompt = args.str("prompt").unwrap_or("").to_string();
    let mut agent = Agent::with_mcp(ccfg, &id, ctx.mcp.clone());
    agent.ctx.goal.lock().unwrap().root = false;
    if fork {
        // a fork replays the caller's completed turns and keeps its logged plan mode. dsh's seed
        // carries the parent's system nodes (head and in-history updates), so the child's first
        // request projects against them like a later request of the parent: same prefix.
        agent.system = seed.0.to_string();
        agent.seeded = true;
        agent.history = seed.1.to_vec();
        let (logged, told) = {
            let p = ctx.plan.st.lock().unwrap();
            (p.logged, p.told)
        };
        let mut c = agent.ctx.plan.st.lock().unwrap();
        c.logged = logged;
        c.told = told;
    }
    let inbox = agent.ctx.jobs.clone();
    agent.ctx.sub = Some(Arc::new(Link { id: id.clone(), depth, tree: link.tree.clone(), inbox: inbox.clone(), parent: Some((link.id.clone(), link.inbox.clone())) }));
    let node = Arc::new(Node {
        id: id.clone(),
        parent: link.id.clone(),
        depth,
        label: label.clone(),
        fork,
        inbox: inbox.clone(),
        parent_inbox: link.inbox.clone(),
        agent: Mutex::new(agent),
        busy: AtomicBool::new(true),
        abort: Arc::new(AtomicBool::new(false)),
        tree: link.tree.clone(),
    });
    {
        // messages and job notices reaching an idle child open a turn
        let weak = Arc::downgrade(&node);
        inbox.set_waker(Box::new(move || {
            if let Some(n) = weak.upgrade() {
                if !n.busy.swap(true, Ordering::SeqCst) {
                    n.spawn_run(None);
                }
            }
        }));
    }
    tree.nodes.lock().unwrap().push(node.clone());
    tree.emit(Json::obj().with("t", "subagent").with("agent", id.as_str()).with("parent", link.id.as_str()).with("label", label).with("fork", fork).with("prompt", prompt.as_str()));
    node.spawn_run(Some(Msg::User(vec![prompt, return_guidance(&link.id)])));
    Ok(format!("started subagent {}", id))
}

pub fn send_message(ctx: &crate::tools::Ctx, args: &Json) -> Result<String, String> {
    let link = link_of(ctx, "send_message")?;
    let to = args.str("agent_id").unwrap_or("");
    let text = args.str("message").unwrap_or("");
    if let Some((pid, pinbox)) = &link.parent {
        if pid == to {
            pinbox.push_message(agent_message(&link.id, text));
            return Ok(format!("message delivered to agent {}", to));
        }
    }
    let child = link.tree.upgrade().and_then(|t| t.get(to)).filter(|n| n.parent == link.id);
    match child {
        Some(n) => {
            n.inbox.push_message(agent_message(&link.id, text));
            Ok(format!("message delivered to agent {}", to))
        }
        None => Err(format!("subagent \"{}\" is unavailable", to)),
    }
}

/// Is `id` below `ancestor` in the tree?
fn descends(tree: &Tree, id: &str, ancestor: &str) -> bool {
    let mut cur = id.to_string();
    while let Some(n) = tree.get(&cur) {
        if n.parent == ancestor {
            return true;
        }
        cur = n.parent.clone();
    }
    false
}

pub fn interrupt_agent(ctx: &crate::tools::Ctx, args: &Json) -> Result<String, String> {
    let link = link_of(ctx, "interrupt_agent")?;
    let id = args.str("agent_id").unwrap_or("");
    if let Some(t) = link.tree.upgrade() {
        if descends(&t, id, &link.id) {
            if let Some(n) = t.get(id) {
                n.interrupt();
            }
        }
    }
    Ok(format!("interrupt requested for agent {}", id))
}

pub fn list_agents(ctx: &crate::tools::Ctx, args: &Json) -> Result<String, String> {
    let link = link_of(ctx, "list_agents")?;
    let descendants = args.str("scope") == Some("descendants");
    let nodes = link.tree.upgrade().map(|t| t.nodes().into_iter().filter(|n| if descendants { descends(&t, &n.id, &link.id) } else { n.parent == link.id }).collect::<Vec<_>>()).unwrap_or_default();
    if nodes.is_empty() {
        return Ok("(no subagents)".into());
    }
    Ok(nodes.iter().map(|n| list_line(&n.id, n.status(), if descendants { Some((&n.parent, n.depth)) } else { None }, &n.label)).collect::<Vec<_>>().join("\n"))
}

/// One `list_agents` row; descendants rows carry the parent and depth.
pub fn list_line(id: &str, status: &str, at: Option<(&str, u32)>, label: &str) -> String {
    let at = at.map(|(p, d)| format!(" parent={} depth={}", p, d)).unwrap_or_default();
    format!("{} [{}]{} — {}", id, status, at, label)
}
