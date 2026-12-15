//! `stdio`: a long-lived JSON-RPC 2.0 session server on stdin/stdout (newline-delimited). The
//! protocol is described in `docs/stdio-protocol.md`; events are the `exec` JSONL objects, sent
//! as `event` notifications with the `session_id` they belong to.

use crate::{p_str, Host};
use mh_core::json::Json;
use mh_core::rpc::{self, Out};
use mh_core::session::{self, Res, Session, Start};
use std::io::BufRead;
use std::sync::{Arc, Mutex};

pub const PROTOCOL: &str = "mh-stdio/1";

struct Server {
    host: Host,
    out: Arc<Out>,
    sessions: Mutex<Vec<Arc<dyn Session>>>,
    /// Notifications that follow the reply being sent.
    after: Mutex<Vec<Json>>,
}

/// Serve until stdin ends (or `shutdown`); then every session is closed.
pub fn serve(host: Host, input: impl BufRead, out: Arc<Out>) {
    let s = Server { host, out, sessions: Mutex::new(Vec::new()), after: Mutex::new(Vec::new()) };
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
            None => return true, // a response: we send no requests
        };
        let id = match m.get("id") {
            Some(i) => i.clone(),
            None => return true, // notifications: none defined towards the server
        };
        let params = m.get("params").cloned().unwrap_or(Json::obj());
        let r = s.call(&method, &params);
        let reply = match r {
            Ok(v) => rpc::result(id, v),
            Err((code, msg)) => rpc::error(id, code, &msg),
        };
        s.out.send(&reply);
        for n in s.after.lock().unwrap().drain(..) {
            s.out.send(&n);
        }
        method != "shutdown"
    });
    for x in s.sessions.lock().unwrap().drain(..) {
        x.close();
    }
}

impl Server {
    fn session(&self, p: &Json) -> Res<Arc<dyn Session>> {
        let l = self.sessions.lock().unwrap();
        match p.str("session_id") {
            Some(id) => l.iter().find(|x| x.id() == id).cloned().ok_or((session::NO_SESSION, format!("no session {}", id))),
            // with a single session the id may be left out
            None if l.len() == 1 => Ok(l[0].clone()),
            None => Err((rpc::INVALID_PARAMS, "session_id is required".into())),
        }
    }

    fn call(&self, method: &str, p: &Json) -> Res<Json> {
        let ok = || Json::obj().with("ok", true);
        match method {
            "initialize" => Ok(Json::obj().with("protocol", PROTOCOL).with("server", self.host.info.clone())),
            "shutdown" => Ok(ok()),
            "session/start" => {
                let b = |k: &str, d: bool| p.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
                let st = Start {
                    workdir: p_str(p, "workdir"),
                    effort: p_str(p, "effort"),
                    history: p.get("history").cloned().filter(|h| !matches!(h, Json::Null)),
                    id: p_str(p, "session_id"),
                    cwd: p_str(p, "cwd"),
                    interactive: b("interactive", true),
                    title: b("title", false),
                    plan: b("plan", false),
                };
                if let Some(id) = &st.id {
                    if self.sessions.lock().unwrap().iter().any(|x| &x.id() == id) {
                        return Err((session::REJECTED, format!("session {} is already open", id)));
                    }
                }
                let out = self.out.clone();
                let slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
                let sid = slot.clone();
                let sink: session::Sink = Arc::new(move |mut e: Json| {
                    e.set("session_id", sid.lock().unwrap().as_str());
                    out.send(&rpc::notification("event", Some(e)));
                });
                let x = (self.host.factory)(st, sink).map_err(|e| (rpc::INVALID_PARAMS, e))?;
                *slot.lock().unwrap() = x.id();
                let info = x.info();
                self.sessions.lock().unwrap().push(x.clone());
                // the state as it starts (plan mode, MCP servers that could not be used)
                self.after.lock().unwrap().push(rpc::notification("event", Some(Json::obj().with("type", "state").with("state", x.state()).with("session_id", x.id()))));
                Ok(info)
            }
            "session/list" => Ok(Json::obj().with("sessions", Json::Arr(self.sessions.lock().unwrap().iter().map(|x| x.info().with("busy", x.busy())).collect()))),
            "session/state" => Ok(self.session(p)?.state()),
            "session/history" => self.session(p)?.history(),
            "session/close" => {
                let x = self.session(p)?;
                x.close();
                self.sessions.lock().unwrap().retain(|y| y.id() != x.id());
                Ok(ok())
            }
            "turn/start" => {
                let x = self.session(p)?;
                let atts = p.get("attachments").and_then(|a| a.as_arr()).cloned().unwrap_or_default();
                let n = x.start_turn(p.str("text").unwrap_or(""), &atts, p_str(p, "effort"))?;
                Ok(Json::obj().with("turn", n))
            }
            "turn/interrupt" => {
                self.session(p)?.interrupt();
                Ok(ok())
            }
            "plan/set" => {
                let active = p.get("active").and_then(|v| v.as_bool()).ok_or((rpc::INVALID_PARAMS, "active (bool) is required".to_string()))?;
                Ok(Json::obj().with("text", self.session(p)?.set_plan(active)?))
            }
            "plan/review" => Ok(Json::obj().with("ok", self.session(p)?.plan_review(p.str("decision").unwrap_or(""), p.str("feedback").unwrap_or(""))?)),
            "goal/set" => self.session(p)?.goal(p.str("action").unwrap_or(""), p.str("objective").unwrap_or("")),
            "agent/interrupt" => {
                let a = p.str("agent_id").ok_or((rpc::INVALID_PARAMS, "agent_id is required".to_string()))?;
                self.session(p)?.interrupt_agent(a)?;
                Ok(ok())
            }
            "question/answer" => {
                let q = p.str("id").ok_or((rpc::INVALID_PARAMS, "id is required".to_string()))?;
                Ok(Json::obj().with("ok", self.session(p)?.answer(q, p.get("answers").unwrap_or(&Json::Null))?))
            }
            _ => Err((rpc::METHOD_NOT_FOUND, format!("unknown method {}", method))),
        }
    }
}
