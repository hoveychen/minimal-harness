//! Subagents and messaging: `invoke_subagent`, `define_subagent`, `manage_subagents`,
//! `send_message`, and `ask_question`'s wait for the host's answer. Every agent (the root too)
//! has an inbox under its conversation id. A subagent gets its prompt as a `<SYSTEM_MESSAGE>`
//! from its parent, runs its turns on its own thread, and when a busy period ends the parent gets
//! agy's "has gone idle" message with its last answer. Texts as captured (UPSTREAM.md).

use crate::agent::{Agent, Input};
use crate::prompt::{self, PRIORITY_HIGH};
use crate::task::Tasks;
use crate::tools::{flag, req, s, Env};
use crate::{Cfg, Inbox};
use mh_core::json::Json;
use mh_core::session::Sink;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

/// A `define_subagent` type.
#[derive(Clone, Debug)]
pub struct TypeDef {
    pub name: String,
    pub description: String,
    pub system: String,
    pub write: bool,
    pub mcp: bool,
    pub sub: bool,
}

pub struct Node {
    pub id: String,
    pub type_name: String,
    pub role: String,
    pub parent: String,
    agent: Mutex<Agent>,
    pub inbox: Arc<Inbox>,
    busy: AtomicBool,
    abort: Arc<AtomicBool>,
    killed: AtomicBool,
    /// Unix seconds of its last step (`lastStepTime`).
    last: std::sync::atomic::AtomicU64,
}

pub struct Hub {
    me: Weak<Hub>,
    pub cfg: Arc<Cfg>,
    pub tasks: Arc<Tasks>,
    /// A host answers `ask_question` (stdio); without one the tool is refused.
    pub interactive: bool,
    nodes: Mutex<Vec<Arc<Node>>>,
    routes: Mutex<Vec<(String, Arc<Inbox>)>>,
    types: Mutex<Vec<TypeDef>>,
    /// Internal events of every subagent (tagged `agent`) and `question` requests.
    sink: Mutex<Option<Sink>>,
    questions: Mutex<Vec<(String, Option<Json>)>>,
    qcv: Condvar,
}

impl Hub {
    pub fn new(cfg: Arc<Cfg>, interactive: bool) -> Arc<Hub> {
        Arc::new_cyclic(|me| Hub { me: me.clone(), cfg, tasks: Tasks::new(), interactive, nodes: Mutex::new(Vec::new()), routes: Mutex::new(Vec::new()), types: Mutex::new(Vec::new()), sink: Mutex::new(None), questions: Mutex::new(Vec::new()), qcv: Condvar::new() })
    }

    pub fn set_sink(&self, s: Sink) {
        *self.sink.lock().unwrap() = Some(s);
    }

    pub fn emit(&self, e: Json) {
        let s = self.sink.lock().unwrap().clone();
        if let Some(s) = s {
            s(e);
        }
    }

    pub fn register(&self, id: &str, inbox: Arc<Inbox>) {
        self.routes.lock().unwrap().push((id.to_string(), inbox));
    }

    fn route(&self, id: &str) -> Option<Arc<Inbox>> {
        self.routes.lock().unwrap().iter().find(|r| r.0 == id).map(|r| r.1.clone())
    }

    pub fn type_def(&self, name: &str) -> Option<TypeDef> {
        self.types.lock().unwrap().iter().find(|t| t.name == name).cloned()
    }

    pub fn any_running(&self) -> bool {
        self.nodes.lock().unwrap().iter().any(|n| !n.killed.load(Ordering::SeqCst) && (n.busy.load(Ordering::SeqCst) || !n.inbox.is_empty()))
    }

    pub fn to_json(&self) -> Json {
        Json::Arr(self.nodes.lock().unwrap().iter().map(|n| Json::obj().with("id", n.id.as_str()).with("parent", n.parent.as_str()).with("type", n.type_name.as_str()).with("role", n.role.as_str()).with("status", n.status())).collect())
    }

    pub fn interrupt(&self, id: &str) -> bool {
        match self.nodes.lock().unwrap().iter().find(|n| n.id == id) {
            Some(n) => {
                n.abort.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    fn kill(&self, n: &Arc<Node>) {
        n.killed.store(true, Ordering::SeqCst);
        n.abort.store(true, Ordering::SeqCst);
        self.tasks.kill_owner(&n.id);
        let kids: Vec<Arc<Node>> = self.nodes.lock().unwrap().iter().filter(|c| c.parent == n.id && !c.killed.load(Ordering::SeqCst)).cloned().collect();
        for c in kids {
            self.kill(&c);
        }
    }

    pub fn teardown(&self) {
        let all: Vec<Arc<Node>> = self.nodes.lock().unwrap().clone();
        for n in all {
            self.kill(&n);
        }
        self.tasks.teardown();
        // wake any question wait
        self.qcv.notify_all();
    }

    /// `ask_question`: a `question` event, then wait for [`Hub::answer`] (or the turn's abort).
    pub fn ask(&self, agent: &str, questions: Json, abort: &AtomicBool) -> Result<String, String> {
        let qs = questions.as_arr().cloned().unwrap_or_default();
        if qs.is_empty() {
            return Err("questions is required".into());
        }
        if !self.interactive {
            // agy -p answers every question with nothing
            return Ok(answer_text(qs.len(), &Json::Arr(qs.iter().map(|_| Json::Arr(Vec::new())).collect())));
        }
        let id = format!("q-{:08x}", mh_core::util::rand64() as u32);
        self.questions.lock().unwrap().push((id.clone(), None));
        let mut e = Json::obj().with("t", "question").with("id", id.as_str()).with("questions", Json::Arr(qs.clone()));
        if self.nodes.lock().unwrap().iter().any(|n| n.id == agent) {
            e.set("agent", agent);
        }
        self.emit(e);
        let mut g = self.questions.lock().unwrap();
        let answers = loop {
            let i = match g.iter().position(|q| q.0 == id) {
                Some(i) => i,
                None => return Err("the question was withdrawn".into()),
            };
            if let Some(a) = g[i].1.clone() {
                g.remove(i);
                break a;
            }
            if abort.load(Ordering::Relaxed) {
                g.remove(i);
                return Err(mh_core::msg::ABORTED.into());
            }
            g = self.qcv.wait_timeout(g, Duration::from_millis(100)).unwrap().0;
        };
        drop(g);
        Ok(answer_text(qs.len(), &answers))
    }

    pub fn answer(&self, id: &str, answers: &Json) -> bool {
        let mut g = self.questions.lock().unwrap();
        match g.iter_mut().find(|q| q.0 == id && q.1.is_none()) {
            Some(q) => {
                q.1 = Some(answers.clone());
                self.qcv.notify_all();
                true
            }
            None => false,
        }
    }

    fn spawn_node(&self, n: Arc<Node>, first: Option<Input>) {
        if n.killed.load(Ordering::SeqCst) || n.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let hub = match self.me.upgrade() {
            Some(h) => h,
            None => return,
        };
        n.abort.store(false, Ordering::SeqCst);
        std::thread::spawn(move || {
            let mut first = first;
            loop {
                hub.emit(Json::obj().with("t", "busy").with("on", true).with("agent", n.id.as_str()));
                let id = n.id.clone();
                let h2 = hub.clone();
                let mut on = move |mut e: Json| {
                    e.set("agent", id.as_str());
                    h2.emit(e);
                };
                let r = {
                    let mut a = n.agent.lock().unwrap();
                    let r = a.turn(first.take().unwrap_or(Input::Wake), &n.abort, &mut on);
                    r.map(|_| a.last_text())
                };
                let killed = n.killed.load(Ordering::SeqCst);
                n.last.store(prompt::now_secs() as u64, Ordering::SeqCst);
                if !killed {
                    let text = match &r {
                        Ok(t) => t.clone(),
                        Err(e) => format!("[Error] The subagent stopped: {}", e),
                    };
                    if let Some(p) = hub.route(&n.parent) {
                        p.message("system", PRIORITY_HIGH, &format!("Subagent {} has gone idle. This was the subagent's most recent response: {}", n.id, text));
                    }
                }
                n.busy.store(false, Ordering::SeqCst);
                hub.emit(Json::obj().with("t", "busy").with("on", false).with("agent", n.id.as_str()));
                if killed || n.inbox.is_empty() || n.busy.swap(true, Ordering::SeqCst) {
                    break;
                }
                n.abort.store(false, Ordering::SeqCst);
            }
        });
    }
}

impl Node {
    fn status(&self) -> &'static str {
        if self.killed.load(Ordering::SeqCst) {
            "killed"
        } else if self.busy.load(Ordering::SeqCst) {
            "running"
        } else {
            "idle"
        }
    }
}

pub fn invoke(env: &Env, a: &Json) -> Result<String, String> {
    let type_name = req(a, "TypeName")?;
    let role = req(a, "Role")?;
    let prompt = req(a, "Prompt")?;
    if let Some(w) = s(a, "Workspace").filter(|w| !w.is_empty() && *w != "inherit") {
        return Err(format!("Workspace mode {:?} is not supported here; use 'inherit'", w));
    }
    let hub = env.hub;
    let llm = match s(a, "Model").filter(|m| !m.is_empty() && *m != "inherit") {
        Some(m) => env.cfg.models.iter().find(|x| x.0 == m).map(|x| x.1.clone()),
        None => None,
    };
    let kind = if type_name == "self" {
        None
    } else {
        Some(hub.type_def(type_name).ok_or_else(|| format!("unknown subagent type {:?}; use 'self' or define it first with define_subagent", type_name))?)
    };
    let id = crate::new_id();
    let inbox = Inbox::new();
    let agent = Agent::child(env.cfg.clone(), hub.clone(), &id, env.agent, inbox.clone(), kind.as_ref(), llm);
    let n = Arc::new(Node { id: id.clone(), type_name: type_name.to_string(), role: role.to_string(), parent: env.agent.to_string(), agent: Mutex::new(agent), inbox: inbox.clone(), busy: AtomicBool::new(false), abort: Arc::new(AtomicBool::new(false)), killed: AtomicBool::new(false), last: std::sync::atomic::AtomicU64::new(prompt::now_secs() as u64) });
    hub.register(&id, inbox.clone());
    hub.nodes.lock().unwrap().push(n.clone());
    let (w, wn) = (Arc::downgrade(hub), Arc::downgrade(&n));
    inbox.set_waker(Arc::new(move || {
        if let (Some(h), Some(n)) = (w.upgrade(), wn.upgrade()) {
            h.spawn_node(n, None);
        }
    }));
    hub.emit(Json::obj().with("t", "subagent").with("parent", env.agent).with("label", role).with("fork", false).with("prompt", prompt).with("agent", id.as_str()));
    // the prompt reaches the subagent as a message from its parent
    inbox.push(prompt::system_message(env.agent, PRIORITY_HIGH, prompt, &prompt::utc_now()));
    hub.spawn_node(n, Some(Input::Wake));
    let rec = Json::obj().with("conversationId", id.as_str()).with("logAbsoluteUri", transcript_uri(env, &id)).with("workspaceUris", Json::Arr(vec![prompt::file_uri(env.cwd).into()]));
    Ok(format!("Created the following subagent:\n{}\nThe subagent will send you a message when it has completed its task or requires guidance. There is no need to poll for its response.", prompt::protojson(&rec, 0)))
}

/// agy's transcript of a conversation (named in its texts; not written here).
fn transcript_uri(env: &Env, id: &str) -> String {
    prompt::file_uri(&env.cfg.app_data_dir.join("brain").join(id).join(".system_generated").join("logs").join("transcript.jsonl"))
}

/// agy's `ask_question` result: `A<n>: <answer>` per question (several choices joined by `, `,
/// a question without an answer `User Skipped` — both inferred).
fn answer_text(n: usize, answers: &Json) -> String {
    (0..n)
        .map(|i| {
            let a = match answers.as_arr().and_then(|a| a.get(i)).and_then(|a| a.as_arr()) {
                Some(v) => v.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", "),
                None => "User Skipped".to_string(),
            };
            format!("A{}: {}", i + 1, a)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn define(env: &Env, a: &Json) -> Result<String, String> {
    let name = req(a, "Name")?.trim();
    if name.is_empty() || name == "self" {
        return Err(format!("invalid subagent name {:?}", name));
    }
    let t = TypeDef { name: name.to_string(), description: req(a, "Description")?.to_string(), system: req(a, "SystemPrompt")?.to_string(), write: flag(a, "EnableWriteTools"), mcp: flag(a, "EnableMCPTools"), sub: flag(a, "EnableSubagentTools") };
    let mut types = env.hub.types.lock().unwrap();
    types.retain(|x| x.name != t.name);
    types.push(t);
    Ok(format!("Subagent {} defined successfully. It can now be invoked via invoke_subagent.", Json::Str(name.to_string()).to_string()))
}

pub fn manage(env: &Env, a: &Json) -> Result<String, String> {
    let action = s(a, "Action").filter(|x| !x.is_empty()).ok_or("Action is required")?;
    let hub = env.hub;
    let mine: Vec<Arc<Node>> = hub.nodes.lock().unwrap().iter().filter(|n| n.parent == env.agent && !n.killed.load(Ordering::SeqCst)).cloned().collect();
    let killed = |ns: &[&Arc<Node>]| format!("Successfully killed {} subagent(s) and their descendants.\nKilled roles: {}", ns.len(), ns.iter().map(|n| n.role.as_str()).collect::<Vec<_>>().join(", "));
    match action {
        "list" => {
            let v: Vec<Json> = mine
                .iter()
                .map(|n| {
                    Json::obj()
                        .with("role", n.role.as_str())
                        .with("type", n.type_name.as_str())
                        .with("conversationId", n.id.as_str())
                        .with("transcript", transcript_uri(env, &n.id))
                        .with("state", n.status())
                        .with("lastStepTime", prompt::rfc3339(n.last.load(Ordering::SeqCst) as i64, 0, true))
                })
                .collect();
            Ok(format!("You have {} active subagent(s):\n{}", v.len(), prompt::go_json(&Json::Arr(v))))
        }
        "kill" => {
            let ids: Vec<String> = a.get("ConversationIds").and_then(|v| v.as_arr()).map(|v| v.iter().filter_map(|x| x.as_str().map(|y| y.to_string())).collect()).unwrap_or_default();
            if ids.is_empty() {
                return Err("ConversationIds is required for kill".into());
            }
            let mut done = Vec::new();
            for id in &ids {
                done.push(mine.iter().find(|n| &n.id == id).ok_or_else(|| format!("subagent {} not found", id))?);
            }
            for n in &done {
                hub.kill(n);
            }
            Ok(killed(&done))
        }
        "kill_all" => {
            for n in &mine {
                hub.kill(n);
            }
            Ok(killed(&mine.iter().collect::<Vec<_>>()))
        }
        x => Err(format!("unknown Action {:?}", x)),
    }
}

pub fn send_message(env: &Env, a: &Json) -> Result<String, String> {
    let to = req(a, "Recipient")?;
    let msg = req(a, "Message")?;
    if to == env.agent {
        return Err("cannot send a message to yourself".into());
    }
    let inbox = env.hub.route(to).ok_or_else(|| format!("no agent with conversation ID {}", to))?;
    inbox.message(env.agent, PRIORITY_HIGH, msg);
    Ok(format!("Message sent to {}.", Json::Str(to.to_string()).to_string()))
}
