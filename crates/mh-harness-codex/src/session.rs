//! The codex-like harness as a long-lived headless session ([`mh_core::session::Session`]): one
//! agent, its turns on a worker thread, events out through [`mh_core::event::Mapper`]. No plan mode,
//! goals or subagents (the trait's `unsupported` defaults).

use crate::agent::{self, Agent, Config, Usage};
use crate::wire::{self, Backend};
use mh_core::event::Mapper;
use mh_core::json::Json;
use mh_core::session::{Res, Session, Sink, Start, BUSY, REJECTED};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub const HARNESS: &str = "codex";

pub struct CodexSession {
    me: Weak<CodexSession>,
    id: String,
    workdir: String,
    model: String,
    agent: Mutex<Agent>,
    busy: AtomicBool,
    abort: Arc<AtomicBool>,
    turns: AtomicU64,
    totals: Mutex<Usage>,
    out: Mutex<Mapper>,
    sink: Sink,
}

/// Start a session (or resume one: `st.history` = `{thread, items}`).
pub fn start(mut cfg: Config, backend: Arc<dyn Backend>, st: Start, sink: Sink) -> Result<Arc<dyn Session>, String> {
    if let Some(d) = st.workdir.as_deref().filter(|d| !d.is_empty()) {
        cfg.workdir = std::fs::canonicalize(d).map_err(|e| format!("workdir {}: {}", d, e))?;
        if !cfg.workdir.is_dir() {
            return Err(format!("workdir {} is not a directory", d));
        }
    }
    if let Some(e) = st.effort.filter(|e| !e.is_empty()) {
        agent::effort_name(&e)?;
        cfg.effort = Some(e);
    }
    let resumed = st.history.as_ref().and_then(|h| h.str("thread")).map(String::from);
    let id = resumed.or(st.id.filter(|i| !i.is_empty())).unwrap_or_else(crate::ids::v7);
    let model = cfg.model.clone();
    let mut a = Agent::new(cfg, backend, &id);
    if let Some(items) = st.history.as_ref().and_then(|h| h.get("items")).and_then(|i| i.as_arr()) {
        a.history = items.clone();
    }
    Ok(Arc::new_cyclic(|me| CodexSession {
        me: me.clone(),
        workdir: a.cfg.workdir.to_string_lossy().into_owned(),
        model,
        totals: Mutex::new(a.totals),
        agent: Mutex::new(a),
        id,
        busy: AtomicBool::new(false),
        abort: Arc::new(AtomicBool::new(false)),
        turns: AtomicU64::new(0),
        out: Mutex::new(Mapper::new()),
        sink,
    }))
}

impl CodexSession {
    fn internal(&self, e: &Json) {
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

    fn spawn_run(&self, content: Vec<Json>, effort: Option<String>) {
        let Some(me) = self.me.upgrade() else { return };
        std::thread::spawn(move || {
            let n = me.turns.fetch_add(1, Ordering::SeqCst) + 1;
            me.host(Json::obj().with("type", "turn.started").with("turn", n).with("reason", "user"));
            let before = *me.totals.lock().unwrap();
            let r = {
                let mut a = me.agent.lock().unwrap();
                if effort.is_some() {
                    a.cfg.effort = effort;
                }
                let abort = me.abort.clone();
                let r = a.turn(content, &abort, &mut |e| me.internal(&e));
                *me.totals.lock().unwrap() = a.totals;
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
            me.host(done.with("settled", true));
            me.host(Json::obj().with("type", "state").with("state", me.state()));
        });
    }
}

fn b64decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return Err("bad base64".into()),
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// The user message content for typed text and attachments (codex: images as `input_image`
/// before the text; files are named in the text).
pub fn input(text: &str, atts: &[Json]) -> Result<Vec<Json>, String> {
    let mut parts = Vec::new();
    let mut files = Vec::new();
    for a in atts {
        match a.str("type").unwrap_or("") {
            "image" => {
                let (media, data) = match a.get("preview") {
                    Some(p) if p.str("data").is_some() => (p.str("media").unwrap_or("image/png"), p.str("data").unwrap()),
                    _ => (a.str("media").unwrap_or("image/png"), a.str("data").ok_or("image attachment: missing data")?),
                };
                parts.push(Json::obj().with("type", "input_image").with("image_url", format!("data:{};base64,{}", media, data)).with("detail", "high"));
            }
            "file" => {
                let path = match (a.str("path"), a.str("data")) {
                    (Some(p), _) => p.to_string(),
                    (None, Some(d)) => {
                        let name = a.str("name").filter(|n| !n.is_empty()).unwrap_or("attachment");
                        let dir = std::env::temp_dir().join(format!("mh-codex-att-{}", mh_core::util::rand64()));
                        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                        let p = dir.join(name);
                        std::fs::write(&p, b64decode(d)?).map_err(|e| e.to_string())?;
                        p.to_string_lossy().into_owned()
                    }
                    _ => return Err("file attachment: needs data or path".into()),
                };
                files.push(path);
            }
            t => return Err(format!("unknown attachment type {:?}", t)),
        }
    }
    let mut t = text.to_string();
    for f in files {
        t.push_str(&format!("\n\nAttached file: {}", f));
    }
    if !t.trim().is_empty() {
        parts.push(wire::input_text(t.trim_start_matches('\n')));
    }
    Ok(parts)
}

impl Session for CodexSession {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn info(&self) -> Json {
        let effort = self.agent.try_lock().map(|a| a.cfg.effort.clone().unwrap_or_else(|| a.model.default_effort.to_string())).unwrap_or_default();
        Json::obj().with("session_id", self.id.as_str()).with("harness", HARNESS).with("model", self.model.as_str()).with("workdir", self.workdir.as_str()).with("effort", effort)
    }

    fn start_turn(&self, text: &str, atts: &[Json], effort: Option<String>) -> Res<u64> {
        if text.trim().is_empty() && atts.is_empty() {
            return Err((REJECTED, "empty message".into()));
        }
        if let Some(e) = &effort {
            agent::effort_name(e).map_err(|m| (REJECTED, m))?;
        }
        let content = input(text, atts).map_err(|e| (REJECTED, e))?;
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err((BUSY, "session is busy".into()));
        }
        self.abort.store(false, Ordering::Relaxed);
        let n = self.turns.load(Ordering::SeqCst) + 1;
        self.spawn_run(content, effort);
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
        Json::obj().with("busy", self.busy()).with("plan", false).with("review", Json::Null).with("goal", Json::Null).with("agents", Json::Arr(vec![])).with("mcp_errors", Json::Arr(vec![])).with("usage", usage)
    }

    fn history(&self) -> Res<Json> {
        if self.busy() {
            return Err((BUSY, "session is busy".into()));
        }
        let a = self.agent.try_lock().map_err(|_| (BUSY, "session is busy".to_string()))?;
        Ok(Json::obj().with("session_id", self.id.as_str()).with("workdir", self.workdir.as_str()).with("cwd", self.workdir.as_str()).with("history", agent::history_to_json(&a)))
    }

    fn close(&self) {
        self.abort.store(true, Ordering::Relaxed);
        if let Ok(a) = self.agent.try_lock() {
            a.code_mode.terminate_all();
            a.exec.close();
        }
    }
}
