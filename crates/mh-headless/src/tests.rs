//! Protocol tests: both servers driven over an in-memory stdin/stdout by a fake [`Session`].

use crate::{mcp, stdio, Host};
use mh_core::json::Json;
use mh_core::rpc::Out;
use mh_core::session::{self, Res, Session, Sink, Start};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A session that answers "echo: <text>"; the text "block" waits until interrupted, then fails.
struct Fake {
    id: String,
    sink: Sink,
    busy: Arc<AtomicBool>,
    turns: AtomicU64,
    stop: Arc<(Mutex<bool>, Condvar)>,
    plan: Mutex<bool>,
    start: Start,
}

impl Session for Fake {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn info(&self) -> Json {
        Json::obj().with("session_id", self.id.as_str()).with("harness", "fake").with("resumed", self.start.history.is_some())
    }
    fn start_turn(&self, text: &str, attachments: &[Json], _effort: Option<String>) -> Res<u64> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err((session::BUSY, "busy".into()));
        }
        let n = self.turns.fetch_add(1, Ordering::SeqCst) + 1;
        *self.stop.0.lock().unwrap() = false;
        let (sink, busy, stop, text, natt) = (self.sink.clone(), self.busy.clone(), self.stop.clone(), text.to_string(), attachments.len());
        std::thread::spawn(move || {
            sink(Json::obj().with("type", "turn.started").with("turn", n).with("reason", "user"));
            if text == "block" {
                sink(Json::obj().with("type", "item.started").with("item", Json::obj().with("type", "tool_call").with("name", "bash").with("arguments", "{\"command\":\"sleep 30\"}")));
                let (m, c) = &*stop;
                let mut g = m.lock().unwrap();
                while !*g {
                    g = c.wait(g).unwrap();
                }
                drop(g);
                busy.store(false, Ordering::SeqCst);
                sink(Json::obj().with("type", "turn.failed").with("turn", n).with("error", Json::obj().with("message", "aborted")).with("settled", true));
                return;
            }
            sink(Json::obj().with("type", "subagent.started").with("agent", "a1").with("label", "helper"));
            sink(Json::obj().with("type", "item.completed").with("agent", "a1").with("item", Json::obj().with("type", "agent_message").with("text", "sub says hi")));
            sink(Json::obj().with("type", "item.completed").with("item", Json::obj().with("type", "agent_message").with("text", format!("echo: {} ({} att)", text, natt))));
            busy.store(false, Ordering::SeqCst);
            sink(Json::obj().with("type", "turn.completed").with("turn", n).with("usage", Json::obj()).with("settled", true));
        });
        Ok(n)
    }
    fn interrupt(&self) {
        *self.stop.0.lock().unwrap() = true;
        self.stop.1.notify_all();
    }
    fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
    fn state(&self) -> Json {
        Json::obj().with("busy", self.busy()).with("plan", *self.plan.lock().unwrap())
    }
    fn history(&self) -> Res<Json> {
        if self.busy() {
            return Err((session::BUSY, "busy".into()));
        }
        Ok(Json::obj().with("session_id", self.id.as_str()).with("history", Json::Arr(vec![])))
    }
    fn close(&self) {
        self.interrupt();
    }
    fn set_plan(&self, active: bool) -> Res<String> {
        *self.plan.lock().unwrap() = active;
        Ok(if active { "plan on" } else { "plan off" }.into())
    }
}

fn host() -> Host {
    let n = Arc::new(AtomicU64::new(0));
    let factory: Arc<session::Factory> = Arc::new(move |st: Start, sink: Sink| {
        let id = st.id.clone().unwrap_or_else(|| format!("s{}", n.fetch_add(1, Ordering::SeqCst) + 1));
        let plan = Mutex::new(st.plan);
        let x: Arc<dyn Session> = Arc::new(Fake { id, sink, busy: Arc::default(), turns: AtomicU64::new(0), stop: Arc::new((Mutex::new(false), Condvar::new())), plan, start: st });
        Ok(x)
    });
    Host { info: Json::obj().with("name", "mh-test").with("version", "9.9"), factory }
}

/// stdin fed line by line from the test.
struct ChanIn {
    rx: Receiver<String>,
    buf: Vec<u8>,
}

impl Read for ChanIn {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.buf.is_empty() {
            match self.rx.recv() {
                Ok(s) => self.buf = s.into_bytes(),
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        Ok(n)
    }
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Peer {
    tx: Option<Sender<String>>,
    out: Shared,
    seen: usize,
    done: std::thread::JoinHandle<()>,
}

impl Peer {
    fn start(mcp_mode: bool) -> Peer {
        let (tx, rx) = channel();
        let out = Shared::default();
        let o = Arc::new(Out::new(Box::new(out.clone())));
        let done = std::thread::spawn(move || {
            let input = std::io::BufReader::new(ChanIn { rx, buf: Vec::new() });
            if mcp_mode {
                mcp::serve(host(), input, o)
            } else {
                stdio::serve(host(), input, o)
            }
        });
        Peer { tx: Some(tx), out, seen: 0, done }
    }

    fn send(&self, s: &str) {
        self.tx.as_ref().unwrap().send(format!("{}\n", s)).unwrap();
    }

    fn lines(&self) -> Vec<Json> {
        let b = self.out.0.lock().unwrap().clone();
        String::from_utf8(b).unwrap().lines().map(|l| Json::parse(l).unwrap()).collect()
    }

    /// Wait for the next message (after those already taken) that `f` accepts; returns it and
    /// everything before it.
    fn until(&mut self, f: impl Fn(&Json) -> bool) -> (Json, Vec<Json>) {
        let t = Instant::now();
        loop {
            let l = self.lines();
            if let Some(i) = l[self.seen..].iter().position(&f) {
                let before = l[self.seen..self.seen + i].to_vec();
                let m = l[self.seen + i].clone();
                self.seen += i + 1;
                return (m, before);
            }
            assert!(t.elapsed() < Duration::from_secs(5), "timed out; output so far:\n{}", l.iter().map(|j| j.to_string()).collect::<Vec<_>>().join("\n"));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn reply(&mut self, id: u64) -> Json {
        self.until(|m| m.get("id").and_then(|i| i.as_f64()) == Some(id as f64) && m.get("method").is_none()).0
    }

    fn close(mut self) -> Vec<Json> {
        self.tx = None;
        let Peer { done, out, .. } = self;
        done.join().unwrap();
        let b = out.0.lock().unwrap().clone();
        String::from_utf8(b).unwrap().lines().map(|l| Json::parse(l).unwrap()).collect()
    }
}

fn err_code(m: &Json) -> Option<f64> {
    m.get("error").and_then(|e| e.num("code"))
}

fn event<'a>(ty: &'a str) -> impl Fn(&Json) -> bool + 'a {
    move |m: &Json| m.str("method") == Some("event") && m.get("params").and_then(|p| p.str("type")) == Some(ty)
}

#[test]
fn stdio_session_flow() {
    let mut p = Peer::start(false);
    p.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
    let r = p.reply(1);
    assert_eq!(r.get("result").unwrap().str("protocol"), Some(stdio::PROTOCOL));
    assert_eq!(r.get("result").unwrap().get("server").unwrap().str("name"), Some("mh-test"));

    // no session yet
    p.send(r#"{"jsonrpc":"2.0","id":2,"method":"turn/start","params":{"text":"hi"}}"#);
    assert_eq!(err_code(&p.reply(2)), Some(-32602.0));

    p.send(r#"{"jsonrpc":"2.0","id":3,"method":"session/start","params":{"plan":true}}"#);
    let r = p.reply(3);
    assert_eq!(r.get("result").unwrap().str("session_id"), Some("s1"));
    // the state follows the reply
    let (st, _) = p.until(event("state"));
    let st = st.get("params").unwrap();
    assert_eq!(st.str("session_id"), Some("s1"));
    assert_eq!(st.get("state").unwrap().get("plan").unwrap().as_bool(), Some(true));

    // a turn, session_id left out (single session); events carry the session id
    p.send(r#"{"jsonrpc":"2.0","id":4,"method":"turn/start","params":{"text":"hi","attachments":[{"type":"file","name":"a.txt","data":"eA=="}]}}"#);
    assert_eq!(p.reply(4).get("result").unwrap().num("turn"), Some(1.0));
    let (done, before) = p.until(event("turn.completed"));
    assert_eq!(done.get("params").unwrap().get("settled").unwrap().as_bool(), Some(true));
    let msg = before.iter().rev().find(|m| m.get("params").and_then(|p| p.get("item")).and_then(|i| i.str("text")).is_some()).unwrap();
    assert_eq!(msg.get("params").unwrap().get("item").unwrap().str("text"), Some("echo: hi (1 att)"));
    assert!(before.iter().all(|m| m.get("params").unwrap().str("session_id") == Some("s1")));

    // busy, interrupt
    p.send(r#"{"jsonrpc":"2.0","id":5,"method":"turn/start","params":{"text":"block"}}"#);
    p.reply(5);
    p.until(event("item.started"));
    p.send(r#"{"jsonrpc":"2.0","id":6,"method":"turn/start","params":{"text":"again"}}"#);
    assert_eq!(err_code(&p.reply(6)), Some(session::BUSY as f64));
    p.send(r#"{"jsonrpc":"2.0","id":7,"method":"session/history","params":{"session_id":"s1"}}"#);
    assert_eq!(err_code(&p.reply(7)), Some(session::BUSY as f64));
    p.send(r#"{"jsonrpc":"2.0","id":8,"method":"turn/interrupt","params":{}}"#);
    p.reply(8);
    let (f, _) = p.until(event("turn.failed"));
    assert_eq!(f.get("params").unwrap().get("error").unwrap().str("message"), Some("aborted"));

    // plan, history, unsupported, unknown session, second session, list, close
    p.send(r#"{"jsonrpc":"2.0","id":9,"method":"plan/set","params":{"active":false}}"#);
    assert_eq!(p.reply(9).get("result").unwrap().str("text"), Some("plan off"));
    p.send(r#"{"jsonrpc":"2.0","id":10,"method":"session/history","params":{}}"#);
    assert_eq!(p.reply(10).get("result").unwrap().str("session_id"), Some("s1"));
    p.send(r#"{"jsonrpc":"2.0","id":11,"method":"goal/set","params":{"action":"create","objective":"x"}}"#);
    assert_eq!(err_code(&p.reply(11)), Some(session::UNSUPPORTED as f64));
    p.send(r#"{"jsonrpc":"2.0","id":12,"method":"session/state","params":{"session_id":"nope"}}"#);
    assert_eq!(err_code(&p.reply(12)), Some(session::NO_SESSION as f64));
    p.send(r#"{"jsonrpc":"2.0","id":13,"method":"session/start","params":{"session_id":"old","history":[]}}"#);
    let r = p.reply(13);
    assert_eq!(r.get("result").unwrap().get("resumed").unwrap().as_bool(), Some(true));
    p.send(r#"{"jsonrpc":"2.0","id":14,"method":"session/start","params":{"session_id":"old"}}"#);
    assert_eq!(err_code(&p.reply(14)), Some(session::REJECTED as f64));
    // two sessions: the id is required now
    p.send(r#"{"jsonrpc":"2.0","id":15,"method":"session/state","params":{}}"#);
    assert_eq!(err_code(&p.reply(15)), Some(-32602.0));
    p.send(r#"{"jsonrpc":"2.0","id":16,"method":"session/list","params":{}}"#);
    assert_eq!(p.reply(16).get("result").unwrap().get("sessions").unwrap().as_arr().unwrap().len(), 2);
    p.send(r#"{"jsonrpc":"2.0","id":17,"method":"session/close","params":{"session_id":"old"}}"#);
    p.reply(17);
    p.send(r#"{"jsonrpc":"2.0","id":18,"method":"nope","params":{}}"#);
    assert_eq!(err_code(&p.reply(18)), Some(-32601.0));
    p.send("not json");
    let (e, _) = p.until(|m| m.get("error").is_some());
    assert_eq!(err_code(&e), Some(-32700.0));
    p.send(r#"{"jsonrpc":"2.0","id":19,"method":"shutdown"}"#);
    p.reply(19);
    // shutdown ends the server without EOF
    let t = Instant::now();
    while !p.done.is_finished() {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }
    p.close();
}

fn call(id: u64, name: &str, args: &str, token: Option<&str>) -> String {
    let meta = token.map(|t| format!(r#","_meta":{{"progressToken":"{}"}}"#, t)).unwrap_or_default();
    format!(r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"{}","arguments":{}{}}}}}"#, id, name, args, meta)
}

fn texts(r: &Json) -> Vec<String> {
    r.get("result").unwrap().get("content").unwrap().as_arr().unwrap().iter().map(|c| c.str("text").unwrap().to_string()).collect()
}

#[test]
fn mcp_legacy_run_reply_cancel() {
    let mut p = Peer::start(true);
    p.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#);
    let r = p.reply(1);
    assert_eq!(r.get("result").unwrap().str("protocolVersion"), Some("2025-06-18"));
    p.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    p.send(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#);
    assert_eq!(p.reply(2).get("result").unwrap().str("protocolVersion"), Some(mcp::VERSIONS[0]));
    p.send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#);
    let r = p.reply(3);
    let names: Vec<_> = r.get("result").unwrap().get("tools").unwrap().as_arr().unwrap().iter().map(|t| t.str("name").unwrap().to_string()).collect();
    assert_eq!(names, ["run", "reply"]);
    assert!(r.get("result").unwrap().get("resultType").is_none());

    p.send(&call(4, "run", r#"{"prompt":"task"}"#, Some("tk")));
    let (r, before) = p.until(|m| m.get("id").and_then(|i| i.as_f64()) == Some(4.0));
    let res = r.get("result").unwrap();
    assert_eq!(res.get("isError").unwrap().as_bool(), Some(false));
    assert_eq!(texts(&r)[0], "echo: task (0 att)");
    assert!(texts(&r)[1].starts_with("session_id: s1"));
    assert_eq!(res.get("structuredContent").unwrap().str("session_id"), Some("s1"));
    let prog: Vec<_> = before.iter().filter(|m| m.str("method") == Some("notifications/progress")).map(|m| m.get("params").unwrap().str("message").unwrap().to_string()).collect();
    assert_eq!(prog[0], "session_id: s1");
    assert!(prog.contains(&"[a1] sub says hi".to_string()), "{:?}", prog);
    assert!(prog.contains(&"[a1] subagent started: helper".to_string()), "{:?}", prog);

    p.send(&call(5, "reply", r#"{"session_id":"s1","prompt":"more"}"#, None));
    let (r, before) = p.until(|m| m.get("id").and_then(|i| i.as_f64()) == Some(5.0));
    assert_eq!(texts(&r)[0], "echo: more (0 att)");
    assert!(before.is_empty(), "no progress without a token");

    p.send(&call(6, "reply", r#"{"session_id":"zz","prompt":"x"}"#, None));
    assert_eq!(p.reply(6).get("result").unwrap().get("isError").unwrap().as_bool(), Some(true));
    p.send(&call(7, "run", r#"{"prompt":"  "}"#, None));
    assert_eq!(p.reply(7).get("result").unwrap().get("isError").unwrap().as_bool(), Some(true));

    // cancellation: interrupts the turn, no response; the session continues
    p.send(&call(8, "reply", r#"{"session_id":"s1","prompt":"block"}"#, Some("t8")));
    p.until(|m| m.get("params").and_then(|p| p.str("message")).map_or(false, |s| s.starts_with("bash:")));
    p.send(&call(9, "reply", r#"{"session_id":"s1","prompt":"x"}"#, None));
    assert!(texts(&p.reply(9))[0].contains("still working"));
    p.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":8,"reason":"user"}}"#);
    p.send(r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#);
    p.reply(10);
    // wait until the session is free again, then continue it
    let t = Instant::now();
    loop {
        p.send(&call(11, "reply", r#"{"session_id":"s1","prompt":"after"}"#, None));
        let r = p.reply(11);
        if texts(&r)[0] == "echo: after (0 att)" {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{}", r.to_string());
        std::thread::sleep(Duration::from_millis(10));
    }
    let all = p.close();
    assert!(!all.iter().any(|m| m.get("id").and_then(|i| i.as_f64()) == Some(8.0) && m.get("method").is_none()), "a cancelled call gets no response");
}

#[test]
fn mcp_stateless_2026() {
    let mut p = Peer::start(true);
    p.send(r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}"#);
    let r = p.reply(1);
    let res = r.get("result").unwrap();
    assert_eq!(res.str("resultType"), Some("complete"));
    assert_eq!(res.get("supportedVersions").unwrap().as_arr().unwrap()[0].as_str(), Some(mcp::MODERN[0]));
    assert_eq!(res.get("_meta").unwrap().get("io.modelcontextprotocol/serverInfo").unwrap().str("name"), Some("mh-test"));

    let meta = |v: &str, caps: bool| {
        let c = if caps { r#","io.modelcontextprotocol/clientCapabilities":{}"# } else { "" };
        format!(r#""_meta":{{"io.modelcontextprotocol/protocolVersion":"{}"{}}}"#, v, c)
    };
    p.send(&format!(r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{{}}}}}"#, meta("2030-01-01", true)));
    let r = p.reply(2);
    assert_eq!(err_code(&r), Some(-32022.0));
    assert_eq!(r.get("error").unwrap().get("data").unwrap().str("requested"), Some("2030-01-01"));
    p.send(&format!(r#"{{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{{{}}}}}"#, meta(mcp::MODERN[0], false)));
    assert_eq!(err_code(&p.reply(3)), Some(-32602.0));
    p.send(&format!(r#"{{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{{{}}}}}"#, meta(mcp::MODERN[0], true)));
    let r = p.reply(4);
    assert_eq!(r.get("result").unwrap().str("resultType"), Some("complete"));
    p.send(&format!(r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"run","arguments":{{"prompt":"go"}},{}}}}}"#, meta(mcp::MODERN[0], true)));
    let r = p.reply(5);
    assert_eq!(r.get("result").unwrap().str("resultType"), Some("complete"));
    assert_eq!(texts(&r)[0], "echo: go (0 att)");
    p.close();
}
