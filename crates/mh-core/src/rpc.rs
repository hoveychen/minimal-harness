//! JSON-RPC 2.0 over newline-delimited JSON (one message per line, no embedded newlines): the
//! framing shared by the MCP client (`mh-mcp`), the MCP server and the `stdio` session protocol.

use crate::json::Json;
use std::io::{BufRead, Write};
use std::sync::Mutex;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

/// Read messages until EOF (or until `f` returns false). Blank lines are skipped; a line that is
/// not JSON is handed over as `Err(reason)` with the line's start.
pub fn read_lines(mut r: impl BufRead, mut f: impl FnMut(Result<Json, String>) -> bool) {
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let m = Json::parse(l).map_err(|e| format!("unparsable line ({}): {}", e, l.chars().take(200).collect::<String>()));
                if !f(m) {
                    return;
                }
            }
        }
    }
}

pub fn request(id: impl Into<Json>, method: &str, params: Json) -> Json {
    Json::obj().with("jsonrpc", "2.0").with("id", id).with("method", method).with("params", params)
}

pub fn notification(method: &str, params: Option<Json>) -> Json {
    let m = Json::obj().with("jsonrpc", "2.0").with("method", method);
    match params {
        Some(p) => m.with("params", p),
        None => m,
    }
}

pub fn result(id: Json, r: Json) -> Json {
    Json::obj().with("jsonrpc", "2.0").with("id", id).with("result", r)
}

pub fn error(id: Json, code: i64, message: &str) -> Json {
    Json::obj().with("jsonrpc", "2.0").with("id", id).with("error", Json::obj().with("code", code as f64).with("message", message))
}

/// A line-oriented sink shared by threads: each message is written whole and flushed.
pub struct Out {
    w: Mutex<Box<dyn Write + Send>>,
}

impl Out {
    pub fn new(w: Box<dyn Write + Send>) -> Out {
        Out { w: Mutex::new(w) }
    }

    pub fn stdout() -> Out {
        Out::new(Box::new(std::io::stdout()))
    }

    pub fn send(&self, j: &Json) {
        let mut s = j.to_string();
        s.push('\n');
        let mut w = self.w.lock().unwrap();
        let _ = w.write_all(s.as_bytes()).and_then(|_| w.flush());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_builders() {
        let mut got = Vec::new();
        read_lines(&b"{\"a\":1}\n\n nope\n{\"b\":2}\n"[..], |m| {
            got.push(m.map(|j| j.to_string()).unwrap_or_else(|e| e));
            true
        });
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], r#"{"a":1}"#);
        assert!(got[1].starts_with("unparsable line"));
        assert_eq!(error(Json::from(3u64), METHOD_NOT_FOUND, "x").to_string(), r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"x"}}"#);
        assert_eq!(notification("n", None).to_string(), r#"{"jsonrpc":"2.0","method":"n"}"#);
    }
}
