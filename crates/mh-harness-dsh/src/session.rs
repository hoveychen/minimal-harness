//! The dsh-like harness as a long-lived headless session ([`mh_core::session::Session`]): the
//! host side of dongle-agent's web UI session (agent.rs `Session`) without the web server and the
//! store — one agent, its subagent tree, plan mode, goal, inbox wakeups — with its events going
//! out through [`mh_core::event::Mapper`], the same mapping `exec` prints.

use crate::agent::{history_from_json, history_to_json, Agent};
use crate::config::{self, Config};
use crate::{goal, plan, subagent};
use mh_core::event::Mapper;
use mh_core::json::Json;
use mh_core::msg::{Image, Msg, Part, Usage};
use mh_core::provider::Provider;
use mh_core::session::{Res, Session, Sink, Start, BUSY, NOT_FOUND, REJECTED};
use mh_tools::attach::{self, Attachments};
use mh_tools::jobs::Jobs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub const HARNESS: &str = "dsh";

pub struct DshSession {
    me: Weak<DshSession>,
    id: String,
    workdir: String,
    model: String,
    agent: Mutex<Agent>,
    tree: Arc<subagent::Tree>,
    jobs: Arc<Jobs>,
    plan: Arc<plan::Plan>,
    goal: Arc<Mutex<goal::State>>,
    mcp: Arc<mh_mcp::Servers>,
    busy: AtomicBool,
    abort: Arc<AtomicBool>,
    turns: AtomicU64,
    totals: Mutex<Usage>,
    /// Internal events -> public ones; held while sending, so events keep their order.
    out: Mutex<Mapper>,
    sink: Sink,
    /// Generate a title once the first turn's main request has gone out.
    want_title: AtomicBool,
}

/// Attachment copies of this process (dongle's upload store).
fn store() -> &'static Attachments {
    static S: OnceLock<Attachments> = OnceLock::new();
    S.get_or_init(|| Attachments::new(attach::root(None)))
}

/// Start a session (or resume one: `st.history`).
pub fn start(mut cfg: Config, llm: Arc<dyn Provider>, st: Start, sink: Sink) -> Result<Arc<dyn Session>, String> {
    if let Some(d) = st.workdir.as_deref().filter(|d| !d.is_empty()) {
        cfg.workdir = config::canonical_dir(std::path::Path::new(d)).map_err(|e| format!("workdir {}: {}", d, e))?;
        if !cfg.workdir.is_dir() {
            return Err(format!("workdir {} is not a directory", d));
        }
    }
    if let Some(e) = st.effort {
        if !config::EFFORTS.contains(&e.as_str()) {
            return Err(format!("effort must be off|low|high|max, got {}", e));
        }
        cfg.effort = e;
    }
    let id = st.id.filter(|i| !i.is_empty()).unwrap_or_else(crate::agent::new_session_id);
    let model = llm.model().to_string();
    let mut agent = Agent::new(cfg, llm, &id);
    if let Some(h) = &st.history {
        agent.restore(history_from_json(h), st.cwd.as_deref());
    }
    let tree = subagent::Tree::new();
    tree.attach_root(&mut agent);
    agent.ctx.plan.answerer.store(st.interactive, Ordering::SeqCst);
    let s = Arc::new_cyclic(|me| DshSession {
        me: me.clone(),
        workdir: agent.cfg.workdir.to_string_lossy().into_owned(),
        model,
        tree: tree.clone(),
        jobs: agent.ctx.jobs.clone(),
        plan: agent.ctx.plan.clone(),
        goal: agent.ctx.goal.clone(),
        mcp: agent.ctx.mcp.clone(),
        totals: Mutex::new(agent.totals),
        agent: Mutex::new(agent),
        id,
        busy: AtomicBool::new(false),
        abort: Arc::new(AtomicBool::new(false)),
        turns: AtomicU64::new(0),
        out: Mutex::new(Mapper::new()),
        sink,
        want_title: AtomicBool::new(st.title),
    });
    // subagent events, tagged with the agent id
    let w = s.me.clone();
    tree.set_sink(Arc::new(move |e| {
        if let Some(me) = w.upgrade() {
            me.internal(&e);
        }
    }));
    // completion notices arriving while idle open a turn (dsh tool-jobs `wakeup`)
    let w = s.me.clone();
    s.jobs.set_waker(Box::new(move || {
        if let Some(me) = w.upgrade() {
            if !me.busy.swap(true, Ordering::SeqCst) {
                me.spawn_run(None);
            }
        }
    }));
    if st.plan {
        // before any request: no narration (dsh narrates only a switch away from a told mode)
        s.plan.set(true, false);
    }
    Ok(s)
}

impl DshSession {
    fn internal(&self, e: &Json) {
        let mut m = self.out.lock().unwrap();
        for j in m.map(e) {
            (self.sink)(j);
        }
    }

    /// A host event (not from the agent): flushes open text runs first.
    fn host(&self, j: Json) {
        let mut m = self.out.lock().unwrap();
        for f in m.flush() {
            (self.sink)(f);
        }
        (self.sink)(j);
    }

    fn emit_state(&self) {
        self.host(Json::obj().with("type", "state").with("state", self.state()));
    }

    fn goal_drivable(&self) -> bool {
        self.goal.lock().map(|g| g.drivable()).unwrap_or(false)
    }

    /// Work for an idle session: inbox messages, or a goal round with no children running.
    fn has_work(&self) -> bool {
        self.jobs.has_notices() || (self.goal_drivable() && !self.tree.any_running())
    }

    fn settled(&self) -> bool {
        !self.tree.any_running() && !self.has_work()
    }

    /// Run turns (a user message, inbox notices, goal rounds) on a worker thread; `busy` is held.
    fn spawn_run(&self, first: Option<(Msg, Option<String>)>) {
        let me = match self.me.upgrade() {
            Some(m) => m,
            None => return,
        };
        std::thread::spawn(move || {
            let mut first = first;
            loop {
                let n = me.turns.fetch_add(1, Ordering::SeqCst) + 1;
                let reason = if first.is_some() {
                    "user"
                } else if me.jobs.has_notices() {
                    "wake"
                } else {
                    "goal"
                };
                me.host(Json::obj().with("type", "turn.started").with("turn", n).with("reason", reason));
                let before = *me.totals.lock().unwrap();
                let last: Result<(), String>;
                loop {
                    let abort = me.abort.clone();
                    let r = {
                        let mut agent = me.agent.lock().unwrap();
                        let mut on = |e: Json| me.internal(&e);
                        let r = match first.take() {
                            Some((input, effort)) => {
                                if let Some(e) = effort {
                                    agent.cfg.effort = e;
                                }
                                agent.turn_with(input, &abort, &mut on)
                            }
                            None if me.jobs.has_notices() => agent.wake(&abort, &mut on),
                            None if me.tree.any_running() => Ok(()),
                            None => agent.goal_round(&abort, &mut on).unwrap_or(Ok(())),
                        };
                        *me.totals.lock().unwrap() = agent.totals;
                        r
                    };
                    if let Err(e) = &r {
                        if !me.has_work() || me.abort.load(Ordering::Relaxed) {
                            last = r;
                            break;
                        }
                        // the session goes on (dongle logs the error and keeps running)
                        me.internal(&Json::obj().with("t", "error").with("msg", e.as_str()));
                    }
                    if !me.abort.load(Ordering::Relaxed) && me.has_work() {
                        me.emit_state();
                        continue;
                    }
                    last = r;
                    break;
                }
                let after = *me.totals.lock().unwrap();
                me.busy.store(false, Ordering::SeqCst);
                let settled = me.settled();
                let done = match last {
                    Ok(()) => {
                        let usage = Json::obj().with("input_tokens", after.prompt - before.prompt).with("cached_input_tokens", after.cache_hit - before.cache_hit).with("output_tokens", after.output - before.output);
                        Json::obj().with("type", "turn.completed").with("turn", n).with("usage", usage)
                    }
                    Err(e) => Json::obj().with("type", "turn.failed").with("turn", n).with("error", Json::obj().with("message", e)),
                };
                me.host(done.with("settled", settled));
                me.emit_state();
                // a notice that landed after the turn's last check
                if !me.abort.load(Ordering::Relaxed) && me.has_work() && !me.busy.swap(true, Ordering::SeqCst) {
                    continue;
                }
                break;
            }
        });
    }

    /// Kick an idle session that has work (a created or resumed goal).
    fn kick(&self) {
        if self.has_work() && !self.busy.swap(true, Ordering::SeqCst) {
            self.abort.store(false, Ordering::Relaxed);
            self.spawn_run(None);
        }
    }
}

/// The user message for typed text and attachments (dsh order: attachments first, then the text).
fn input(text: &str, atts: &[Json]) -> Result<Msg, String> {
    if atts.is_empty() {
        return Ok(Msg::User(vec![text.to_string()]));
    }
    let mut parts = Vec::new();
    for a in atts {
        let name = a.str("name").unwrap_or("");
        match a.str("type").unwrap_or("") {
            "image" => {
                // the client normalizes (dongle web/app.js): the stored copy plus the request version
                let n = |o: &Json, k: &str| o.num(k).map(|v| v as u32).filter(|v| *v > 0).ok_or(format!("image attachment: missing {}", k));
                let norm = attach::b64decode(a.str("data").ok_or("image attachment: missing data")?)?;
                let p = a.get("preview").ok_or("image attachment: missing preview")?;
                let preview = Image { media_type: p.str("media").unwrap_or("").to_string(), data: p.str("data").ok_or("image attachment: missing preview data")?.to_string() };
                let (_, at) = store().add_image(if name.is_empty() { "image" } else { name }, &norm, a.str("media").unwrap_or(""), n(a, "w")?, n(a, "h")?, preview.clone(), n(p, "w")?, n(p, "h")?)?;
                parts.push(Part::Text(attach::image_text(&at)));
                parts.push(Part::Image(preview));
            }
            "file" => {
                let (name, data) = match (a.str("data"), a.str("path")) {
                    (Some(d), _) => (name.to_string(), attach::b64decode(d)?),
                    (None, Some(p)) => {
                        let n = if name.is_empty() { std::path::Path::new(p).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default() } else { name.to_string() };
                        (n, std::fs::read(p).map_err(|e| format!("file attachment {}: {}", p, e))?)
                    }
                    _ => return Err("file attachment: needs data or path".into()),
                };
                let (_, at) = store().add_file(&name, &data)?;
                parts.push(Part::Text(attach::file_text(&at)));
            }
            t => return Err(format!("unknown attachment type {:?}", t)),
        }
    }
    if !text.is_empty() {
        parts.push(Part::Text(text.to_string()));
    }
    Ok(Msg::UserParts(parts))
}

impl Session for DshSession {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn info(&self) -> Json {
        let effort = self.agent.try_lock().map(|a| a.cfg.effort.clone()).unwrap_or_default();
        Json::obj().with("session_id", self.id.as_str()).with("harness", HARNESS).with("model", self.model.as_str()).with("workdir", self.workdir.as_str()).with("effort", effort)
    }

    fn start_turn(&self, text: &str, atts: &[Json], effort: Option<String>) -> Res<u64> {
        if text.trim().is_empty() && atts.is_empty() {
            return Err((REJECTED, "empty message".into()));
        }
        if let Some(e) = &effort {
            if !config::EFFORTS.contains(&e.as_str()) {
                return Err((REJECTED, format!("effort must be off|low|high|max, got {}", e)));
            }
        }
        let msg = input(text, atts).map_err(|e| (REJECTED, e))?;
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err((BUSY, "session is busy".into()));
        }
        if self.want_title.swap(false, Ordering::SeqCst) {
            // dongle: a model title once the first main request has gone out, from the text blocks
            let src = match &msg {
                Msg::UserParts(ps) => ps.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect::<Vec<_>>().join("\n"),
                _ => text.to_string(),
            };
            let (w, id) = (self.me.clone(), self.id.clone());
            let mut agent = self.agent.lock().unwrap();
            let llm = agent.ctx.llm.clone();
            agent.on_request = Some(Box::new(move || {
                std::thread::spawn(move || match crate::title::generate(&*llm, &id, &src) {
                    Ok(t) => {
                        if let Some(me) = w.upgrade() {
                            me.host(Json::obj().with("type", "title").with("title", t));
                        }
                    }
                    Err(e) => eprintln!("minimal-harness: session title: {}", e),
                });
            }));
        }
        self.abort.store(false, Ordering::Relaxed);
        let n = self.turns.load(Ordering::SeqCst) + 1;
        self.spawn_run(Some((msg, effort)));
        Ok(n)
    }

    fn interrupt(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }

    fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn state(&self) -> Json {
        let g = match self.goal.lock().unwrap().goal.clone() {
            Some(g) => Json::obj().with("id", g.id.as_str()).with("objective", g.objective.as_str()).with("phase", g.phase).with("rounds", g.rounds_started).with("max", g.max_rounds).with("armed", g.armed).with("blocked", g.blocked.map(|b| b.1).unwrap_or_default()),
            None => Json::Null,
        };
        let t = *self.totals.lock().unwrap();
        let usage = Json::obj().with("input_tokens", t.prompt).with("cached_input_tokens", t.cache_hit).with("output_tokens", t.output);
        Json::obj()
            .with("busy", self.busy())
            .with("plan", self.plan.effective())
            .with("review", self.plan.reviewing().map(Json::from).unwrap_or(Json::Null))
            .with("goal", g)
            .with("agents", self.tree.to_json())
            .with("mcp_errors", self.mcp.failed_json())
            .with("usage", usage)
    }

    fn history(&self) -> Res<Json> {
        if self.busy() {
            return Err((BUSY, "session is busy".into()));
        }
        let a = self.agent.try_lock().map_err(|_| (BUSY, "session is busy".to_string()))?;
        Ok(Json::obj().with("session_id", self.id.as_str()).with("workdir", self.workdir.as_str()).with("cwd", a.ctx.cwd().to_string_lossy().as_ref()).with("history", history_to_json(&a.history)))
    }

    fn close(&self) {
        self.abort.store(true, Ordering::Relaxed);
        self.tree.teardown();
        self.jobs.teardown();
    }

    /// `/plan` and `/plan off` (dsh-plan-mode command): returns the UI text.
    fn set_plan(&self, active: bool) -> Res<String> {
        let (narration, text) = self.plan.set(active, self.busy());
        if let Some(n) = narration {
            // dsh agent.inject: claimed at the next step, does not wake the agent
            self.jobs.push_quiet(vec![n.to_string()]);
        }
        self.emit_state();
        Ok(text.to_string())
    }

    fn plan_review(&self, decision: &str, feedback: &str) -> Res<bool> {
        let a = match decision {
            "approve" => plan::Answer::Approve,
            "keep" => plan::Answer::Keep(feedback.trim().to_string()),
            "dismiss" => plan::Answer::Dismiss,
            _ => return Err((REJECTED, "decision must be approve, keep or dismiss".into())),
        };
        let ok = self.plan.answer(a);
        self.emit_state();
        Ok(ok)
    }

    /// Host goal actions (dsh `/goal` command and goal bar): invisible to the model.
    fn goal(&self, action: &str, objective: &str) -> Res<Json> {
        let r = {
            let mut st = self.goal.lock().unwrap();
            let cur = st.goal.as_ref().map(|g| (g.id.clone(), g.revision));
            match (action, cur) {
                ("create", _) => st.create(objective, None).map(|_| ()),
                ("pause", Some((id, rev))) => st.pause(&id, rev),
                ("resume", Some((id, rev))) => st.resume(&id, rev),
                ("clear", _) => {
                    st.clear();
                    Ok(())
                }
                ("pause" | "resume", None) => Err("no current goal".into()),
                _ => Err("action must be create, pause, resume or clear".into()),
            }
        };
        if r.is_ok() && action == "pause" && self.busy() {
            // a host pause cancels the running turn
            self.interrupt();
        }
        self.emit_state();
        r.map_err(|e| (REJECTED, e))?;
        if action == "create" || action == "resume" {
            self.kick();
        }
        Ok(self.state())
    }

    fn interrupt_agent(&self, agent: &str) -> Res<()> {
        match self.tree.get(agent) {
            Some(n) => {
                n.interrupt();
                Ok(())
            }
            None => Err((NOT_FOUND, format!("no agent {}", agent))),
        }
    }
}
