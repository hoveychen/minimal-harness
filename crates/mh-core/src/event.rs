//! The headless event stream.
//!
//! Harnesses emit internal events: JSON objects tagged `"t"` (the dongle-agent UI's event log,
//! kept as is so a UI can consume them unchanged). [`Mapper`] turns them into the public stream,
//! shaped like `codex exec --json`: one JSON object per line, tagged `"type"`, tool calls and
//! messages as items. `exec` prints these lines on stdout; the `stdio` JSON-RPC mode sends the same
//! objects as notifications.
//!
//! | public `type` | from internal `t` | fields |
//! |---|---|---|
//! | `session.started` | (host) | `session_id`, `harness`, `model` |
//! | `turn.started` | (host) | `turn` |
//! | `item.delta` | `text`, `reasoning`, `tool_start`, `tool_args` | `item_id`, `item_type` (`agent_message`/`reasoning`/`tool_call`), `delta`, `name` (tool_call start) |
//! | `item.completed` (`agent_message`, `reasoning`) | end of a text/reasoning run | `item: {id, type, text}` |
//! | `item.started` (`tool_call`) | `tool_call` | `item: {id, type, name, arguments}` |
//! | `item.completed` (`tool_call`) | `tool_result` | `item: {id, type, name, arguments, output, is_error, images?}` |
//! | `item.updated` (`todo_list`) | `todos` | `item: {id, type, items}` |
//! | `usage` | `usage` | `prompt_tokens`, `cache_hit_tokens`, `output_tokens` (one model request) |
//! | `retry` | `retry` | `attempt`, `max`, `delay_ms`, `reason` |
//! | `notice` | `notice` | `text` |
//! | `compaction` | `compaction` | `shadowed`, `prompt_tokens`, `cache_hit_tokens` |
//! | `offload` | `offload` | `images`, `bytes`, `kept` |
//! | `system_update` | `system_update` | `plan` |
//! | `goal_round` | `goal_round` | `text` |
//! | `plan_review` | `plan_review` | `plan` |
//! | `subagent.started` | `subagent` | `parent`, `label`, `fork`, `prompt` |
//! | `subagent.status` | `busy` of a subagent | `status` (`running` / `idle`) |
//! | `error` | `error` | `message` (the turn goes on) |
//! | `turn.completed` | (host) | `usage: {input_tokens, cached_input_tokens, output_tokens}` |
//! | `turn.failed` | (host) | `error: {message}` |
//!
//! Events of a delegated subagent carry `"agent": "<id>"`.

use crate::json::Json;

#[derive(Default)]
pub struct Mapper {
    /// Open text/reasoning run per agent: (agent, item type, id, text).
    open: Vec<(String, &'static str, String, String)>,
    /// Tool calls seen: id -> (name, arguments).
    calls: Vec<(String, String, String)>,
    seq: u64,
}

impl Mapper {
    pub fn new() -> Mapper {
        Mapper::default()
    }

    fn next_id(&mut self, kind: &str) -> String {
        self.seq += 1;
        format!("{}_{}", kind, self.seq)
    }

    /// Close the open text/reasoning run of `agent` (its `item.completed`), if any.
    fn close(&mut self, agent: &str, out: &mut Vec<Json>) {
        if let Some(i) = self.open.iter().position(|o| o.0 == agent) {
            let (a, ty, id, text) = self.open.remove(i);
            out.push(tag(Json::obj().with("type", "item.completed").with("item", Json::obj().with("id", id).with("type", ty).with("text", text)), &a));
        }
    }

    /// Close every open run (end of a turn).
    pub fn flush(&mut self) -> Vec<Json> {
        let mut out = Vec::new();
        while let Some(a) = self.open.first().map(|o| o.0.clone()) {
            self.close(&a, &mut out);
        }
        out
    }

    /// Public events for one internal event (zero or more).
    pub fn map(&mut self, e: &Json) -> Vec<Json> {
        let mut out = Vec::new();
        let agent = e.str("agent").unwrap_or("").to_string();
        let t = e.str("t").unwrap_or("");
        let s = |k: &str| e.str(k).unwrap_or("").to_string();
        let n = |k: &str| e.get(k).cloned().unwrap_or(Json::Null);
        match t {
            "text" | "reasoning" => {
                let ty = if t == "text" { "agent_message" } else { "reasoning" };
                let d = s("d");
                let same = self.open.iter().any(|o| o.0 == agent && o.1 == ty);
                if !same {
                    self.close(&agent, &mut out);
                    let id = self.next_id(if t == "text" { "msg" } else { "rsn" });
                    self.open.push((agent.clone(), ty, id, String::new()));
                }
                let o = self.open.iter_mut().find(|o| o.0 == agent).unwrap();
                o.3.push_str(&d);
                let id = o.2.clone();
                out.push(tag(Json::obj().with("type", "item.delta").with("item_id", id).with("item_type", ty).with("delta", d), &agent));
            }
            "tool_start" => {
                self.close(&agent, &mut out);
                out.push(tag(Json::obj().with("type", "item.delta").with("item_id", s("id")).with("item_type", "tool_call").with("name", s("name")).with("delta", ""), &agent));
            }
            "tool_args" => out.push(tag(Json::obj().with("type", "item.delta").with("item_id", s("id")).with("item_type", "tool_call").with("delta", s("d")), &agent)),
            "tool_call" => {
                self.close(&agent, &mut out);
                self.calls.push((s("id"), s("name"), s("args")));
                let item = Json::obj().with("id", s("id")).with("type", "tool_call").with("name", s("name")).with("arguments", s("args"));
                out.push(tag(Json::obj().with("type", "item.started").with("item", item), &agent));
            }
            "tool_result" => {
                let id = s("id");
                let (name, args) = match self.calls.iter().position(|c| c.0 == id) {
                    Some(i) => {
                        let c = self.calls.remove(i);
                        (c.1, c.2)
                    }
                    None => (String::new(), String::new()),
                };
                let mut item = Json::obj().with("id", id).with("type", "tool_call").with("name", name).with("arguments", args).with("output", s("content")).with("is_error", e.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false));
                if let Some(i) = e.get("images") {
                    item.set("images", i.clone());
                }
                out.push(tag(Json::obj().with("type", "item.completed").with("item", item), &agent));
            }
            "todos" => out.push(tag(Json::obj().with("type", "item.updated").with("item", Json::obj().with("id", "todo_list").with("type", "todo_list").with("items", n("todos"))), &agent)),
            "usage" => {
                self.close(&agent, &mut out);
                out.push(tag(Json::obj().with("type", "usage").with("prompt_tokens", n("prompt")).with("cache_hit_tokens", n("cache_hit")).with("output_tokens", n("output")), &agent));
            }
            "retry" => {
                // the failed attempt's partial output is void
                if let Some(i) = self.open.iter().position(|o| o.0 == agent) {
                    self.open.remove(i);
                }
                out.push(tag(Json::obj().with("type", "retry").with("attempt", n("attempt")).with("max", n("max")).with("delay_ms", n("delay_ms")).with("reason", s("reason")), &agent));
            }
            "notice" | "goal_round" => out.push(tag(Json::obj().with("type", t).with("text", s("text")), &agent)),
            "compaction" => out.push(tag(Json::obj().with("type", "compaction").with("shadowed", n("shadowed")).with("prompt_tokens", n("prompt")).with("cache_hit_tokens", n("cache_hit")), &agent)),
            "offload" => out.push(tag(Json::obj().with("type", "offload").with("images", n("images")).with("bytes", n("bytes")).with("kept", n("kept")), &agent)),
            "system_update" => out.push(tag(Json::obj().with("type", "system_update").with("plan", n("plan")), &agent)),
            "plan_review" => out.push(tag(Json::obj().with("type", "plan_review").with("plan", n("plan")), &agent)),
            "subagent" => out.push(tag(Json::obj().with("type", "subagent.started").with("parent", s("parent")).with("label", s("label")).with("fork", e.get("fork").and_then(|b| b.as_bool()).unwrap_or(false)).with("prompt", s("prompt")), &agent)),
            // the root's busy periods are the host's turns
            "busy" if !agent.is_empty() => {
                if e.get("on").and_then(|b| b.as_bool()) == Some(false) {
                    self.close(&agent, &mut out);
                }
                out.push(tag(Json::obj().with("type", "subagent.status").with("status", if e.get("on").and_then(|b| b.as_bool()).unwrap_or(false) { "running" } else { "idle" }), &agent));
            }
            "error" => {
                self.close(&agent, &mut out);
                out.push(tag(Json::obj().with("type", "error").with("message", s("msg")), &agent));
            }
            _ => {}
        }
        out
    }
}

fn tag(mut o: Json, agent: &str) -> Json {
    if !agent.is_empty() {
        o.set("agent", agent);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(t: &str) -> Json {
        Json::obj().with("t", t)
    }

    #[test]
    fn text_runs_become_items() {
        let mut m = Mapper::new();
        let mut all = Vec::new();
        for e in [ev("reasoning").with("d", "hm"), ev("text").with("d", "Hel"), ev("text").with("d", "lo"), ev("tool_call").with("id", "c1").with("name", "read").with("args", "{}"), ev("tool_result").with("id", "c1").with("content", "x").with("is_error", false), ev("usage").with("prompt", 10u64).with("cache_hit", 5u64).with("output", 2u64)] {
            all.extend(m.map(&e));
        }
        all.extend(m.flush());
        let types: Vec<String> = all.iter().map(|j| j.str("type").unwrap().to_string()).collect();
        assert_eq!(types, ["item.delta", "item.completed", "item.delta", "item.delta", "item.completed", "item.started", "item.completed", "usage"]);
        assert_eq!(all[4].get("item").unwrap().to_string(), r#"{"id":"msg_2","type":"agent_message","text":"Hello"}"#);
        assert_eq!(all[6].get("item").unwrap().str("name"), Some("read"));
        assert_eq!(all[7].to_string(), r#"{"type":"usage","prompt_tokens":10,"cache_hit_tokens":5,"output_tokens":2}"#);
    }

    #[test]
    fn retry_drops_the_partial_run_and_agents_are_tagged() {
        let mut m = Mapper::new();
        m.map(&ev("text").with("d", "partial"));
        let r = m.map(&ev("retry").with("attempt", 1u64).with("max", 5u64).with("delay_ms", 500u64).with("reason", "x"));
        assert_eq!(r.len(), 1);
        assert!(m.flush().is_empty());
        let s = m.map(&ev("notice").with("text", "n").with("agent", "a1"));
        assert_eq!(s[0].to_string(), r#"{"type":"notice","text":"n","agent":"a1"}"#);
    }
}
