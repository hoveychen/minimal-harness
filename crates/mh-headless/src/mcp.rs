//! `mcp`: an MCP server on stdio (newline-delimited JSON-RPC 2.0) with two tools, as `codex
//! mcp-server` has `codex` / `codex-reply`:
//! - `run`: start a new session on a prompt, run it until it settles (the turn, the subagents it
//!   started, any goal rounds), return the final message and the `session_id`;
//! - `reply`: continue a session with another prompt.
//! While a call runs, `notifications/progress` report each step when the caller sent a
//! `progressToken`; `notifications/cancelled` interrupts the call's turn.

use crate::{p_str, Host};
use mh_core::json::Json;
use mh_core::rpc::{self, Out};
use mh_core::session::{Session, Start};
use std::io::BufRead;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

/// Protocol revisions we answer with (newest first); the tools, progress and cancellation we use
/// are in all of them.
pub const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The stateless revision (no initialize; every request names its version in `_meta`).
pub const MODERN: [&str; 1] = ["2026-07-28"];
const PV: &str = "io.modelcontextprotocol/protocolVersion";
const UNSUPPORTED_VERSION: i64 = -32022;

struct Entry {
    session: Arc<dyn Session>,
    /// The tool call waiting on this session's events.
    waiter: Arc<Mutex<Option<Sender<Json>>>>,
}

struct Server {
    host: Host,
    out: Arc<Out>,
    sessions: Mutex<Vec<Entry>>,
    /// Running calls: (request id as JSON text, session).
    running: Mutex<Vec<(String, Arc<dyn Session>)>>,
    /// Calls the client cancelled: they get no response (MCP cancellation).
    cancelled: Mutex<Vec<String>>,
}

const INSTRUCTIONS: &str = "run hands a coding task to an autonomous agent working on this machine and returns its final message; reply continues that session.";

const EFFORT: &str = r#"{"type":"string","enum":["off","low","high","max"],"description":"Reasoning effort (default: the server's)."}"#;

fn tools() -> Json {
    let schema = |props: Vec<(&str, Json)>, req: &[&str]| {
        let mut p = Json::obj();
        for (k, v) in props {
            p.set(k, v);
        }
        Json::obj().with("type", "object").with("properties", p).with("required", Json::Arr(req.iter().map(|r| Json::from(*r)).collect()))
    };
    let s = |d: &str| Json::obj().with("type", "string").with("description", d);
    let effort = Json::parse(EFFORT).unwrap();
    Json::Arr(vec![
        Json::obj().with("name", "run").with("title", "Run a coding agent").with(
            "description",
            "Hand a task to a headless coding agent working in a directory on this machine. It reads, edits and runs code with its own tools until the task is done, then returns its final message and a session_id; continue the same conversation with the reply tool.",
        ).with(
            "inputSchema",
            schema(
                vec![
                    ("prompt", s("The task, as you would write it to a colleague.")),
                    ("workdir", s("Directory the agent works in (default: the server's working directory).")),
                    ("effort", effort.clone()),
                    ("plan", Json::obj().with("type", "boolean").with("description", "Start in plan mode: the agent investigates and writes a plan instead of changing files.")),
                ],
                &["prompt"],
            ),
        ),
        Json::obj().with("name", "reply").with("title", "Continue a coding-agent session").with("description", "Send a follow-up prompt to a session started by run (its session_id) and return the agent's final message.").with(
            "inputSchema",
            schema(vec![("session_id", s("The session_id returned by run.")), ("prompt", s("The follow-up message.")), ("effort", effort)], &["session_id", "prompt"]),
        ),
    ])
}

/// Serve until stdin ends; then every session is closed.
pub fn serve(host: Host, input: impl BufRead, out: Arc<Out>) {
    let s = Arc::new(Server { host, out, sessions: Mutex::new(Vec::new()), running: Mutex::new(Vec::new()), cancelled: Mutex::new(Vec::new()) });
    rpc::read_lines(input, |m| {
        let m = match m {
            Ok(m) => m,
            Err(e) => {
                s.out.send(&rpc::error(Json::Null, rpc::PARSE_ERROR, &e));
                return true;
            }
        };
        let method = match m.str("method") {
            Some(x) => x.to_string(),
            None => return true,
        };
        let params = m.get("params").cloned().unwrap_or(Json::obj());
        let id = match m.get("id") {
            Some(i) => i.clone(),
            None => {
                if method == "notifications/cancelled" {
                    if let Some(r) = params.get("requestId") {
                        let key = r.to_string();
                        if let Some((_, x)) = s.running.lock().unwrap().iter().find(|(k, _)| *k == key) {
                            x.interrupt();
                            s.cancelled.lock().unwrap().push(key);
                        }
                    }
                }
                return true;
            }
        };
        // 2026-07-28: a request that names its version in _meta is served statelessly
        let meta = params.get("_meta");
        let modern = meta.and_then(|m| m.str(PV)).map(|v| v.to_string());
        if let Some(v) = &modern {
            if !MODERN.contains(&v.as_str()) {
                let data = Json::obj().with("supported", Json::Arr(MODERN.iter().map(|x| Json::from(*x)).collect())).with("requested", v.as_str());
                let err = Json::obj().with("code", UNSUPPORTED_VERSION as f64).with("message", "Unsupported protocol version").with("data", data);
                s.out.send(&Json::obj().with("jsonrpc", "2.0").with("id", id).with("error", err));
                return true;
            }
            if meta.and_then(|m| m.get("io.modelcontextprotocol/clientCapabilities")).is_none() {
                s.out.send(&rpc::error(id, rpc::INVALID_PARAMS, "missing _meta io.modelcontextprotocol/clientCapabilities"));
                return true;
            }
        }
        let server_info = Json::obj().with("name", s.host.info.str("name").unwrap_or("minimal-harness")).with("version", s.host.info.str("version").unwrap_or(""));
        let finish = {
            let si = server_info.clone();
            let modern = modern.is_some();
            move |r: Json| if modern { r.with("resultType", "complete").with("_meta", Json::obj().with("io.modelcontextprotocol/serverInfo", si.clone())) } else { r }
        };
        match method.as_str() {
            "server/discover" => {
                let r = Json::obj()
                    .with("resultType", "complete")
                    .with("supportedVersions", Json::Arr(MODERN.iter().map(|x| Json::from(*x)).collect()))
                    .with("capabilities", Json::obj().with("tools", Json::obj()))
                    .with("_meta", Json::obj().with("io.modelcontextprotocol/serverInfo", server_info))
                    .with("instructions", INSTRUCTIONS)
                    .with("ttlMs", 3_600_000u64)
                    .with("cacheScope", "public");
                s.out.send(&rpc::result(id, r));
            }
            "initialize" => {
                let asked = params.str("protocolVersion").unwrap_or("");
                let v = if VERSIONS.contains(&asked) { asked } else { VERSIONS[0] };
                let name = s.host.info.str("name").unwrap_or("minimal-harness").to_string();
                let r = Json::obj()
                    .with("protocolVersion", v)
                    .with("capabilities", Json::obj().with("tools", Json::obj()))
                    .with("serverInfo", Json::obj().with("name", name).with("version", s.host.info.str("version").unwrap_or("")))
                    .with("instructions", INSTRUCTIONS);
                s.out.send(&rpc::result(id, r));
            }
            "ping" => s.out.send(&rpc::result(id, Json::obj())),
            "tools/list" => s.out.send(&rpc::result(id, finish(Json::obj().with("tools", tools())))),
            "tools/call" => {
                let s2 = s.clone();
                std::thread::spawn(move || {
                    let r = s2.call_tool(&id, &params);
                    let key = id.to_string();
                    let mut c = s2.cancelled.lock().unwrap();
                    match c.iter().position(|k| *k == key) {
                        Some(i) => {
                            c.remove(i);
                        }
                        None => s2.out.send(&rpc::result(id, finish(r))),
                    }
                });
            }
            _ => s.out.send(&rpc::error(id, rpc::METHOD_NOT_FOUND, &format!("unknown method {}", method))),
        }
        true
    });
    for e in s.sessions.lock().unwrap().drain(..) {
        e.session.close();
    }
}

fn tool_error(msg: &str) -> Json {
    Json::obj().with("content", Json::Arr(vec![Json::obj().with("type", "text").with("text", msg)])).with("isError", true)
}

/// One line for a progress notification.
fn progress_line(e: &Json) -> Option<String> {
    let cut = |s: &str, n: usize| {
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if s.chars().count() > n {
            format!("{}…", s.chars().take(n).collect::<String>())
        } else {
            s
        }
    };
    let who = e.str("agent").map(|a| format!("[{}] ", a)).unwrap_or_default();
    let item = e.get("item");
    let line = match (e.str("type")?, item.and_then(|i| i.str("type"))) {
        ("item.started", Some("tool_call")) => {
            let i = item?;
            format!("{}: {}", i.str("name")?, cut(i.str("arguments").unwrap_or(""), 120))
        }
        ("item.completed", Some("agent_message")) => cut(item?.str("text")?, 160),
        ("subagent.started", _) => format!("subagent started: {}", e.str("label").unwrap_or("")),
        ("retry", _) => format!("retrying: {}", cut(e.str("reason").unwrap_or(""), 120)),
        ("compaction", _) => "context compacted".into(),
        ("goal_round", _) => "goal: next round".into(),
        ("error", _) => format!("error: {}", cut(e.str("message").unwrap_or(""), 160)),
        _ => return None,
    };
    Some(format!("{}{}", who, line))
}

impl Server {
    fn call_tool(&self, id: &Json, p: &Json) -> Json {
        let args = p.get("arguments").cloned().unwrap_or(Json::obj());
        let token = p.get("_meta").and_then(|m| m.get("progressToken")).cloned();
        let prompt = args.str("prompt").unwrap_or("");
        if prompt.trim().is_empty() {
            return tool_error("prompt is required");
        }
        let (session, waiter) = match p.str("name").unwrap_or("") {
            "run" => {
                let waiter: Arc<Mutex<Option<Sender<Json>>>> = Arc::new(Mutex::new(None));
                let w = waiter.clone();
                let st = Start { workdir: p_str(&args, "workdir"), effort: p_str(&args, "effort"), plan: args.get("plan").and_then(|b| b.as_bool()).unwrap_or(false), ..Start::default() };
                let sink = Arc::new(move |e: Json| {
                    if let Some(tx) = &*w.lock().unwrap() {
                        let _ = tx.send(e);
                    }
                });
                match (self.host.factory)(st, sink) {
                    Ok(x) => {
                        self.sessions.lock().unwrap().push(Entry { session: x.clone(), waiter: waiter.clone() });
                        (x, waiter)
                    }
                    Err(e) => return tool_error(&e),
                }
            }
            "reply" => {
                let sid = args.str("session_id").unwrap_or("");
                match self.sessions.lock().unwrap().iter().find(|e| e.session.id() == sid) {
                    Some(e) => (e.session.clone(), e.waiter.clone()),
                    None => return tool_error(&format!("no session {:?} (sessions live as long as this server)", sid)),
                }
            }
            n => return tool_error(&format!("unknown tool {}", n)),
        };
        let (tx, rx) = channel();
        {
            let mut w = waiter.lock().unwrap();
            if w.is_some() || session.busy() {
                return tool_error("this session is still working on another call");
            }
            *w = Some(tx);
        }
        let key = id.to_string();
        self.running.lock().unwrap().push((key.clone(), session.clone()));
        let mut step = 0u64;
        if let Some(t) = &token {
            // first: the session, so a cancelled call can still be continued with reply
            step += 1;
            self.out.send(&rpc::notification("notifications/progress", Some(Json::obj().with("progressToken", t.clone()).with("progress", step).with("message", format!("session_id: {}", session.id())))));
        }
        let r = session.start_turn(prompt, &[], p_str(&args, "effort"));
        let mut answer = String::new();
        let mut failed: Option<String> = None;
        if let Err((_, e)) = r {
            failed = Some(e);
        } else {
            for e in rx.iter() {
                let ty = e.str("type").unwrap_or("");
                if ty == "item.completed" && e.get("agent").is_none() {
                    if let Some(t) = e.get("item").filter(|i| i.str("type") == Some("agent_message")).and_then(|i| i.str("text")) {
                        answer = t.to_string();
                    }
                }
                if let (Some(t), Some(line)) = (&token, progress_line(&e)) {
                    step += 1;
                    self.out.send(&rpc::notification("notifications/progress", Some(Json::obj().with("progressToken", t.clone()).with("progress", step).with("message", line))));
                }
                let settled = e.get("settled").and_then(|b| b.as_bool()).unwrap_or(false);
                match ty {
                    "turn.failed" => {
                        // final even with subagents still running (an interrupted call, a model error)
                        failed = Some(e.get("error").and_then(|x| x.str("message")).unwrap_or("failed").to_string());
                        break;
                    }
                    "turn.completed" if settled => break,
                    _ => {}
                }
            }
        }
        *waiter.lock().unwrap() = None;
        self.running.lock().unwrap().retain(|(k, _)| *k != key);
        let sid = session.id();
        let tail = format!("session_id: {} (continue with the reply tool)", sid);
        let structured = Json::obj().with("session_id", sid.as_str()).with("text", answer.as_str());
        let mut content = Vec::new();
        let is_error = failed.is_some();
        if let Some(f) = failed {
            if !answer.is_empty() {
                content.push(Json::obj().with("type", "text").with("text", answer.as_str()));
            }
            content.push(Json::obj().with("type", "text").with("text", format!("The agent stopped: {}", f)));
        } else {
            content.push(Json::obj().with("type", "text").with("text", if answer.is_empty() { "(no final message)" } else { answer.as_str() }));
        }
        content.push(Json::obj().with("type", "text").with("text", tail));
        Json::obj().with("content", Json::Arr(content)).with("structuredContent", structured).with("isError", is_error)
    }
}
