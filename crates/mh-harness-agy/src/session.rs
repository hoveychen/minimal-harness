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

#[cfg(test)]
mod tests {
    use super::*;
    use mh_core::msg::{Block, Msg, Reply, Stop};
    use mh_core::provider::{Ev, Provider, Req};
    use std::time::{Duration, Instant};

    /// Answers by the last message, so concurrent agents get the right reply.
    struct ByLast;
    impl Provider for ByLast {
        fn model(&self) -> &str {
            "gemini-4-neon"
        }
        fn stream(&self, r: &Req, _on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
            let last = match r.messages.last() {
                Some(Msg::User(t)) => t.join(""),
                Some(Msg::Tool { content, .. }) => content.clone(),
                _ => String::new(),
            };
            let call = |name: &str, args: &str| vec![Block::ToolCall { id: format!("c-{}", name), name: name.into(), args: args.into() }];
            let b = if last.contains("<USER_REQUEST>\nstart") {
                call("ask_question", r#"{"questions":[{"question":"Which?","options":["a","b"]}]}"#)
            } else if last.ends_with("\nA1: b") {
                call("invoke_subagent", r#"{"TypeName":"self","Role":"Helper","Prompt":"subtask"}"#)
            } else if last.contains("priority=MESSAGE_PRIORITY_HIGH content=subtask\n") {
                vec![Block::Text("sub report".into())]
            } else if last.contains("Created the following subagent:\n") {
                vec![Block::Text("waiting".into())]
            } else if last.contains("This was the subagent's most recent response: sub report") {
                vec![Block::Text("all done".into())]
            } else {
                vec![Block::Text(format!("unexpected: {}", last))]
            };
            Ok(Reply { blocks: b, stop: Stop::End, usage: Default::default() })
        }
    }

    #[test]
    fn question_subagent_and_wake() {
        let dir = std::env::temp_dir().join(format!("mh-agy-s-{:x}", mh_core::util::rand64()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Cfg::new(Arc::new(ByLast), dir.clone(), dir.join("app"));
        let evs: Arc<Mutex<Vec<Json>>> = Default::default();
        let e2 = evs.clone();
        let s = start(cfg, Start { interactive: true, ..Default::default() }, Arc::new(move |j| e2.lock().unwrap().push(j))).unwrap();
        s.start_turn("start", &[], None).unwrap();
        let wait = |f: &dyn Fn(&Json) -> bool| {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(j) = evs.lock().unwrap().iter().find(|j| f(j)) {
                    return j.clone();
                }
                assert!(Instant::now() < end, "timed out; events: {:?}", evs.lock().unwrap().iter().map(|j| j.to_string()).collect::<Vec<_>>());
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let q = wait(&|j| j.str("type") == Some("question"));
        assert_eq!(q.get("questions").unwrap().to_string(), r#"[{"question":"Which?","options":["a","b"]}]"#);
        assert_eq!(s.answer("nope", &Json::Arr(vec![])), Ok(false));
        assert_eq!(s.answer(q.str("id").unwrap(), &Json::Arr(vec![Json::Arr(vec!["b".into()])])), Ok(true));
        wait(&|j| j.str("type") == Some("subagent.started"));
        wait(&|j| j.str("type") == Some("turn.completed") && j.get("settled").and_then(|b| b.as_bool()) == Some(true));
        let h = s.history().unwrap();
        let h = h.get("history").unwrap().to_string();
        assert!(h.contains("most recent response: sub report") && h.ends_with(r#"{"type":"text","text":"all done"}]}]"#), "{}", h);
        s.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
