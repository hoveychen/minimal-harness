//! The agy-like harness as a long-lived headless session ([`mh_core::session::Session`]): the
//! root agent, its subagents and background tasks, inbox wakeups, `ask_question` through the
//! `question` event and `question/answer`. Events go out through [`mh_core::event::Mapper`].

use crate::agent::{Agent, Input};
use crate::sub::Hub;
use crate::{Cfg, HARNESS};
use mh_core::event::Mapper;
use mh_core::json::Json;
use mh_core::msg::{Image, Usage};
use mh_core::session::{Res, Session, Sink, Start, BUSY, NOT_FOUND, REJECTED};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub struct AgySession {
    me: Weak<AgySession>,
    id: String,
    workdir: String,
    model: String,
    agent: Mutex<Agent>,
    hub: Arc<Hub>,
    inbox: Arc<crate::Inbox>,
    busy: AtomicBool,
    abort: Arc<AtomicBool>,
    turns: AtomicU64,
    totals: Mutex<Usage>,
    out: Mutex<Mapper>,
    sink: Sink,
}

pub fn start(mut cfg: Cfg, st: Start, sink: Sink) -> Result<Arc<dyn Session>, String> {
    if let Some(d) = st.workdir.as_deref().filter(|d| !d.is_empty()) {
        cfg.workdir = std::fs::canonicalize(d).map_err(|e| format!("workdir {}: {}", d, e))?;
        if !cfg.workdir.is_dir() {
            return Err(format!("workdir {} is not a directory", d));
        }
    }
    if let Some(e) = st.effort {
        if !crate::EFFORTS.contains(&e.as_str()) {
            return Err(format!("effort must be one of {}, got {}", crate::EFFORTS.join("|"), e));
        }
        cfg.effort = e;
    }
    let id = st.id.filter(|i| !i.is_empty()).unwrap_or_else(crate::new_id);
    let cfg = Arc::new(cfg);
    let hub = Hub::new(cfg.clone(), st.interactive);
    let mut agent = Agent::root(cfg.clone(), hub.clone(), &id);
    if let Some(h) = &st.history {
        agent.restore(mh_core::history::from_json(h));
    }
    let s = Arc::new_cyclic(|me| AgySession {
        me: me.clone(),
        workdir: cfg.workdir.to_string_lossy().into_owned(),
        model: cfg.llm.model().to_string(),
        inbox: agent.inbox.clone(),
        agent: Mutex::new(agent),
        hub: hub.clone(),
        id,
        busy: AtomicBool::new(false),
        abort: Arc::new(AtomicBool::new(false)),
        turns: AtomicU64::new(0),
        totals: Mutex::new(Usage::default()),
        out: Mutex::new(Mapper::new()),
        sink,
    });
    let w = s.me.clone();
    hub.set_sink(Arc::new(move |e| {
        if let Some(me) = w.upgrade() {
            me.internal(&e);
        }
    }));
    // a message for the idle root opens a turn
    let w = s.me.clone();
    s.inbox.set_waker(Arc::new(move || {
        if let Some(me) = w.upgrade() {
            if !me.busy.swap(true, Ordering::SeqCst) {
                me.abort.store(false, Ordering::Relaxed);
                me.spawn_run(None);
            }
        }
    }));
    Ok(s)
}

impl AgySession {
    fn internal(&self, e: &Json) {
        if e.str("t") == Some("question") {
            let mut q = Json::obj().with("type", "question").with("id", e.str("id").unwrap_or("")).with("questions", e.get("questions").cloned().unwrap_or(Json::Null));
            if let Some(a) = e.str("agent") {
                q.set("agent", a);
            }
            return self.host(q);
        }
        let mut m = self.out.lock().unwrap();
        for j in m.map(e) {
            (self.sink)(j);
        }
    }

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

    fn settled(&self) -> bool {
        self.inbox.is_empty() && !self.hub.any_running() && !self.hub.tasks.busy()
    }

    fn spawn_run(&self, first: Option<(Input, Option<String>)>) {
        let me = match self.me.upgrade() {
            Some(m) => m,
            None => return,
        };
        std::thread::spawn(move || {
            let mut first = first;
            loop {
                let n = me.turns.fetch_add(1, Ordering::SeqCst) + 1;
                me.host(Json::obj().with("type", "turn.started").with("turn", n).with("reason", if first.is_some() { "user" } else { "wake" }));
                let before = *me.totals.lock().unwrap();
                let r = {
                    let mut agent = me.agent.lock().unwrap();
                    let mut on = |e: Json| me.internal(&e);
                    let input = match first.take() {
                        Some((i, effort)) => {
                            if let Some(e) = effort {
                                agent.effort = e;
                            }
                            i
                        }
                        None => Input::Wake,
                    };
                    let mut r = agent.turn(input, &me.abort, &mut on);
                    // messages that arrived during the turn
                    while r.is_ok() && !me.abort.load(Ordering::Relaxed) && !me.inbox.is_empty() {
                        r = agent.turn(Input::Wake, &me.abort, &mut on);
                    }
                    *me.totals.lock().unwrap() = agent.totals;
                    r
                };
                let after = *me.totals.lock().unwrap();
                me.busy.store(false, Ordering::SeqCst);
                let done = match r {
                    Ok(()) => {
                        let usage = Json::obj().with("input_tokens", after.prompt - before.prompt).with("cached_input_tokens", after.cache_hit - before.cache_hit).with("output_tokens", after.output - before.output);
                        Json::obj().with("type", "turn.completed").with("turn", n).with("usage", usage)
                    }
                    Err(e) => Json::obj().with("type", "turn.failed").with("turn", n).with("error", Json::obj().with("message", e)),
                };
                me.host(done.with("settled", me.settled()));
                me.emit_state();
                if !me.abort.load(Ordering::Relaxed) && !me.inbox.is_empty() && !me.busy.swap(true, Ordering::SeqCst) {
                    continue;
                }
                break;
            }
        });
    }
}

fn images(atts: &[Json]) -> Result<Vec<Image>, String> {
    atts.iter()
        .map(|a| match a.str("type").unwrap_or("") {
            "image" => {
                // the client's request version (`preview`) when present, else the data itself
                let p = a.get("preview").unwrap_or(a);
                let data = p.str("data").ok_or("image attachment: missing data")?;
                let media = p.str("media").or_else(|| p.str("media_type")).or_else(|| a.str("media")).unwrap_or("image/png");
                Ok(Image { media_type: media.to_string(), data: data.to_string() })
            }
            t => Err(format!("attachment type {:?} is not supported by the agy-like harness", t)),
        })
        .collect()
}

impl Session for AgySession {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn info(&self) -> Json {
        let effort = self.agent.try_lock().map(|a| a.effort.clone()).unwrap_or_default();
        Json::obj().with("session_id", self.id.as_str()).with("harness", HARNESS).with("model", self.model.as_str()).with("workdir", self.workdir.as_str()).with("effort", effort)
    }

    fn start_turn(&self, text: &str, atts: &[Json], effort: Option<String>) -> Res<u64> {
        if text.trim().is_empty() && atts.is_empty() {
            return Err((REJECTED, "empty message".into()));
        }
        if let Some(e) = &effort {
            if !crate::EFFORTS.contains(&e.as_str()) {
                return Err((REJECTED, format!("effort must be one of {}, got {}", crate::EFFORTS.join("|"), e)));
            }
        }
        let images = images(atts).map_err(|e| (REJECTED, e))?;
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err((BUSY, "session is busy".into()));
        }
        self.abort.store(false, Ordering::Relaxed);
        let n = self.turns.load(Ordering::SeqCst) + 1;
        self.spawn_run(Some((Input::User { text: text.to_string(), images }, effort)));
        Ok(n)
    }

    fn interrupt(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }

    fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn state(&self) -> Json {
        let t = *self.totals.lock().unwrap();
        let usage = Json::obj().with("input_tokens", t.prompt).with("cached_input_tokens", t.cache_hit).with("output_tokens", t.output);
        Json::obj().with("busy", self.busy()).with("plan", false).with("review", Json::Null).with("goal", Json::Null).with("agents", self.hub.to_json()).with("mcp_errors", self.hub.cfg.mcp.failed_json()).with("usage", usage)
    }

    fn history(&self) -> Res<Json> {
        if self.busy() {
            return Err((BUSY, "session is busy".into()));
        }
        let a = self.agent.try_lock().map_err(|_| (BUSY, "session is busy".to_string()))?;
        Ok(Json::obj().with("session_id", self.id.as_str()).with("workdir", self.workdir.as_str()).with("cwd", a.cwd.to_string_lossy().as_ref()).with("history", mh_core::history::to_json(&a.history)))
    }

    fn close(&self) {
        self.abort.store(true, Ordering::Relaxed);
        self.hub.teardown();
    }

    fn interrupt_agent(&self, agent: &str) -> Res<()> {
        if self.hub.interrupt(agent) {
            Ok(())
        } else {
            Err((NOT_FOUND, format!("no agent {}", agent)))
        }
    }

    fn answer(&self, id: &str, answers: &Json) -> Res<bool> {
        if answers.as_arr().is_none() {
            return Err((REJECTED, "answers must be an array (one array of chosen options per question)".into()));
        }
        Ok(self.hub.answer(id, answers))
    }
}
