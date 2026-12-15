//! MCP client, as dsh's `@deepseek-ai/dsh-mcp-client` (+ `dsh-mcp-resources`) does it.
//!
//! Servers: those of the user's `mcpServers` configuration (a file or an http(s) URL, see
//! `load_config`), plus any the host adds itself (`session`'s `extra`, e.g. Cua Driver for computer
//! use, an optional feature outside this crate; its name `cua-driver-mcp` is reserved then). Two
//! transports: stdio (a child process, newline-delimited JSON-RPC) and Streamable HTTP (spec
//! 2025-06-18: one POST per message, answered with JSON or an SSE stream), whose requests go
//! through the configured forward proxy like web_fetch's.
//!
//! What the model sees follows dsh: tools as `mcp__<server>__<tool>` (`public_tool_name`), the
//! three resource tools and their `## MCP resource servers` section, each server's `instructions`
//! as a `### MCP server: <name>` section, results projected as `projectContent` does.
//!
//! The server set is fixed when a conversation starts (dsh ACP mounts a session's servers once, at
//! session creation). Connections live in a process-wide pool keyed by (name, spec), shared by
//! every conversation; calls on one server are serialized. A dead or timed-out connection is
//! dropped and made again on the next call. With no server nothing is declared, so requests stay
//! byte-identical to the agent without MCP.

use mh_core::http;
use mh_core::json::Json;
use mh_core::msg::{Image, Part, ToolDef};
use mh_tools::{attach, img};
use std::io::{BufRead, BufReader, Read, Write};

use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: &str = "2025-06-18";
const INIT_TIMEOUT: Duration = Duration::from_secs(30);
/// dsh-mcp-client's DEFAULT_TOOL_CALL_TIMEOUT_MS.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The name Cua Driver's server is registered under (dsh's computer-use plugin config).
pub const CUA: &str = "cua-driver-mcp";
/// dsh-mcp-client DEFAULT_MAX_INSTRUCTION_BYTES.
const MAX_INSTRUCTION_BYTES: usize = 32768;

/// How to reach one server.
#[derive(Clone, Debug, PartialEq)]
pub enum Spec {
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)> },
    Http { url: String, headers: Vec<(String, String)> },
}

// ---- naming (dsh) ----

/// dsh-mcp-client `publicToolName`: `mcp__<server>__<raw>` when that is already a valid DeepSeek
/// function name (`[A-Za-z0-9_-]`, ≤ 64); otherwise every invalid UTF-16 code unit becomes `_`, the
/// result is cut to 51 and `_` + the first 12 hex of sha256(`server\0raw`) appended.
pub fn public_tool_name(server: &str, raw: &str) -> String {
    let joined = format!("mcp__{}__{}", server, raw);
    let mut normalized = String::new();
    for c in joined.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            normalized.push(c);
        } else {
            // the JS regex (no `u` flag) replaces each UTF-16 code unit
            for _ in 0..c.len_utf16() {
                normalized.push('_');
            }
        }
    }
    if normalized == joined && normalized.len() <= 64 {
        return normalized;
    }
    let hash = attach::hex(&attach::sha256(format!("{}\0{}", server, raw).as_bytes()));
    let cut: String = normalized.chars().take(64 - 12 - 1).collect();
    format!("{}_{}", cut, &hash[..12])
}

/// dsh-acp `normalizeServerName`: a configured name as the tool namespace. Valid names
/// (`[A-Za-z0-9_-]{1,32}`) stay; blank names or control characters are refused; others become
/// `<runs of invalid characters as _, trimmed of _, first 20, or "server">_<sha256(name)[..8]>`, cut
/// to 32. dsh applies NFKD first; we have no Unicode tables, so a non-ASCII letter counts as
/// invalid (the same for CJK; accented Latin letters lose their base letter here).
pub fn normalize_server_name(name: &str) -> Result<String, String> {
    if name.trim().is_empty() || name.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Err("服务器名不能为空，也不能含控制字符".into());
    }
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.chars().count() <= 32 && name.chars().all(valid) {
        return Ok(name.to_string());
    }
    let mut s = String::new();
    let mut in_run = false;
    for c in name.chars() {
        if valid(c) {
            s.push(c);
            in_run = false;
        } else if !in_run {
            s.push('_');
            in_run = true;
        }
    }
    let t: String = s.trim_matches('_').chars().take(20).collect();
    let t = if t.is_empty() { "server".to_string() } else { t };
    let hash = attach::hex(&attach::sha256(name.as_bytes()));
    Ok(format!("{}_{}", t, &hash[..8]).chars().take(32).collect())
}

/// dsh-mcp-client `connectGeneration`: `### MCP server: <name>\n\n<instructions.trimEnd()>`, empty
/// when there are none; over the byte limit the connection fails.
fn instructions_section(name: &str, init: &Json) -> Result<String, String> {
    let t = init.str("instructions").unwrap_or("").trim_end();
    if t.is_empty() {
        return Ok(String::new());
    }
    let s = format!("### MCP server: {}\n\n{}", name, t);
    if s.len() > MAX_INSTRUCTION_BYTES {
        return Err(format!("server instructions exceed maxInstructionBytes ({})", MAX_INSTRUCTION_BYTES));
    }
    Ok(s)
}

// ---- configuration ----

/// The `mcpServers` object of `j`: Claude Desktop's file (`{"mcpServers":{...}}`) or the device's
/// `GET /api/mcp` answer (`{"set":..,"config":{"mcpServers":{...}}}`).
fn servers_obj(j: &Json) -> Result<&Vec<(String, Json)>, String> {
    let m = j.get("mcpServers").or_else(|| j.get("config").and_then(|c| c.get("mcpServers")));
    match m {
        Some(Json::Obj(m)) => Ok(m),
        Some(_) => Err("mcpServers 必须是对象".into()),
        None => Err("配置里没有 mcpServers".into()),
    }
}

fn str_list(v: Option<&Json>, what: &str) -> Result<Vec<String>, String> {
    match v {
        None => Ok(Vec::new()),
        Some(Json::Arr(a)) => a.iter().map(|x| x.as_str().map(|s| s.to_string()).ok_or_else(|| format!("{} 必须是字符串数组", what))).collect(),
        Some(_) => Err(format!("{} 必须是字符串数组", what)),
    }
}

fn str_map(v: Option<&Json>, what: &str) -> Result<Vec<(String, String)>, String> {
    match v {
        None => Ok(Vec::new()),
        Some(Json::Obj(m)) => m.iter().map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string())).ok_or_else(|| format!("{}.{} 必须是字符串", what, k))).collect(),
        Some(_) => Err(format!("{} 必须是对象（键和值都是字符串）", what)),
    }
}

/// One server entry, checked as dsh-acp checks ACP's (env names, header names and values).
fn parse_spec(v: &Json) -> Result<Spec, String> {
    if !v.is_obj() {
        return Err("必须是对象".into());
    }
    match v.str("type").unwrap_or(if v.get("url").is_some() && v.get("command").is_none() { "http" } else { "stdio" }) {
        "stdio" => {
            let command = v.str("command").filter(|c| !c.is_empty()).ok_or("stdio 服务器要有 command（字符串）")?.to_string();
            let args = str_list(v.get("args"), "args")?;
            let env = str_map(v.get("env"), "env")?;
            for (k, x) in &env {
                if k.is_empty() || k.contains('=') || k.contains('\0') || x.contains('\0') {
                    return Err(format!("env 里有无效的变量 {:?}", k));
                }
            }
            if command.contains('\0') || args.iter().any(|a| a.contains('\0')) {
                return Err("command/args 不能含 NUL".into());
            }
            Ok(Spec::Stdio { command, args, env })
        }
        "http" | "streamable-http" => {
            let url = v.str("url").ok_or("http 服务器要有 url（字符串）")?.to_string();
            let u = http::parse_url(&url).map_err(|_| "url 必须是 http:// 或 https:// 开头的完整地址".to_string())?;
            if u.host.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err("url 无效".into());
            }
            let headers = str_map(v.get("headers"), "headers")?;
            let mut seen: Vec<String> = Vec::new();
            for (k, x) in &headers {
                let token = !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
                if !token || x.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
                    return Err(format!("headers 里有无效的头 {:?}", k));
                }
                let l = k.to_ascii_lowercase();
                if seen.contains(&l) {
                    return Err(format!("headers 里 {} 重复", k));
                }
                if ["host", "content-length", "connection", "transfer-encoding"].contains(&l.as_str()) {
                    return Err(format!("headers 里不能设 {}", k));
                }
                seen.push(l);
            }
            Ok(Spec::Http { url, headers })
        }
        "sse" => Err("不支持旧的 SSE 传输，请改用 \"type\": \"http\"（Streamable HTTP）".into()),
        t => Err(format!("不认识的 type {:?}（只支持 stdio 和 http）", t)),
    }
}

/// The configured servers in configuration order: `(configured name, Ok((name, spec)) | Err(why))`.
/// Names are normalized; a second server with the same normalized name, or one taking Cua Driver's
/// name while it is in use, is refused.
pub fn parse_config(j: &Json, cua_in_use: bool) -> Result<Vec<(String, Result<(String, Spec), String>)>, String> {
    let mut out: Vec<(String, Result<(String, Spec), String>)> = Vec::new();
    for (name, v) in servers_obj(j)? {
        let r = normalize_server_name(name).and_then(|n| {
            if cua_in_use && n == CUA {
                return Err(format!("{} 这个名字留给 Cua Driver（电脑操作）了，请换个名字", CUA));
            }
            if out.iter().any(|(_, r)| matches!(r, Ok((m, _)) if *m == n)) {
                return Err(format!("和前面的服务器重名（规范化后都是 {}）", n));
            }
            parse_spec(v).map(|s| (n, s))
        });
        out.push((name.clone(), r));
    }
    Ok(out)
}

/// The configuration named by `setting`: `off`/`auto`/empty (= none), an http(s) URL or a file
/// path. A URL on the proxy's own host is fetched directly; any other goes through the proxy.
pub fn load_config(setting: &str, proxy: Option<&str>) -> Result<Option<Json>, String> {
    let s = setting;
    let text = match s {
        "" | "off" | "none" | "auto" => return Ok(None),
        u if u.starts_with("http://") || u.starts_with("https://") => {
            let host = http::parse_url(u)?.host;
            let device = proxy.and_then(|p| http::parse_url(p).ok()).map(|p| p.host);
            let proxy = if device.as_deref() == Some(host.as_str()) { None } else { proxy };
            let r = http::send(&http::Request { method: "GET", url: u, headers: vec![], body: &[], proxy, timeout: Duration::from_secs(10) })?;
            let st = r.status;
            let b = r.read_all(1 << 20).map_err(|e| e.to_string())?;
            if st != 200 {
                return Err(format!("读取 MCP 配置失败：{} 返回 HTTP {}", u, st));
            }
            String::from_utf8_lossy(&b).into_owned()
        }
        p => std::fs::read_to_string(p).map_err(|e| format!("读取 MCP 配置 {} 失败：{}", p, e))?,
    };
    Json::parse(&text).map(Some).map_err(|e| format!("MCP 配置不是有效的 JSON：{}", e))
}

// ---- connections ----

enum Ev {
    Msg(Json),
    /// Streamable HTTP: the `mcp-session-id` the server assigned.
    Session(String),
    /// A POST (for request `id`, 0 for a notification or reply) failed.
    Fail(u64, String),
    /// The POST for request `id` ended (after any messages it carried).
    Done(u64),
}

enum Wire {
    Stdio { child: Child, stdin: ChildStdin },
    Http { url: String, headers: Vec<(String, String)>, proxy: Option<String>, session: Option<String>, version: Option<String>, tx: Sender<Ev> },
}

struct Conn {
    name: String,
    wire: Wire,
    rx: Receiver<Ev>,
    next: u64,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Wire::Stdio { child, .. } = &mut self.wire {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The child gets our environment minus credential-shaped variables (as dsh's scrubbedParentEnv).
fn credential_like(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"].iter().any(|w| n.contains(w))
}

fn spawn_stdio(name: &str, mut cmd: Command, env: &[(String, String)]) -> Result<Conn, String> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, _) in std::env::vars_os() {
        if credential_like(&k.to_string_lossy()) {
            cmd.env_remove(&k);
        }
    }
    mh_tools::apply_path(&mut cmd);
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {:?}: {}", cmd.get_program(), e))?;
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let n1 = name.to_string();
    std::thread::spawn(move || {
        mh_core::rpc::read_lines(BufReader::with_capacity(64 * 1024, stdout), |m| match m {
            Ok(j) => tx.send(Ev::Msg(j)).is_ok(),
            Err(e) => {
                eprintln!("minimal-harness: mcp({}): {}", n1, e);
                true
            }
        });
    });
    let n2 = name.to_string();
    std::thread::spawn(move || {
        for l in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !l.trim().is_empty() {
                eprintln!("minimal-harness: mcp({}): {}", n2, l);
            }
        }
    });
    Ok(Conn { name: name.to_string(), wire: Wire::Stdio { child, stdin }, rx, next: 1 })
}

/// Read one HTTP answer to a POST into events: a JSON body (one message or a batch), or an SSE
/// stream whose `message` events carry one message each.
fn read_answer(resp: http::Response, id: u64, tx: &Sender<Ev>) -> Result<(), String> {
    if let Some(s) = resp.header("mcp-session-id") {
        let _ = tx.send(Ev::Session(s.to_string()));
    }
    let st = resp.status;
    let ctype = resp.header("content-type").unwrap_or("").to_ascii_lowercase();
    if st == 202 || st == 204 {
        return Ok(());
    }
    if !(200..300).contains(&st) {
        let b = resp.read_all(2000).unwrap_or_default();
        let body = String::from_utf8_lossy(&b);
        let body = body.trim();
        return Err(if body.is_empty() { format!("HTTP {}", st) } else { format!("HTTP {}: {}", st, body.chars().take(300).collect::<String>()) });
    }
    let send = |j: Json| match j {
        Json::Arr(a) => a.into_iter().all(|m| tx.send(Ev::Msg(m)).is_ok()),
        m => tx.send(Ev::Msg(m)).is_ok(),
    };
    if ctype.starts_with("text/event-stream") {
        let mut r = BufReader::new(resp.body);
        let (mut data, mut event) = (String::new(), String::new());
        let mut line = String::new();
        loop {
            line.clear();
            let n = r.read_line(&mut line).map_err(|e| format!("event stream: {}", e))?;
            let l = line.trim_end_matches(['\r', '\n']);
            if n == 0 || l.is_empty() {
                if !data.is_empty() && (event.is_empty() || event == "message") {
                    match Json::parse(&data) {
                        Ok(j) => {
                            if !send(j) {
                                return Ok(());
                            }
                        }
                        Err(e) => eprintln!("minimal-harness: mcp: unparsable event ({}): {}", e, data.chars().take(200).collect::<String>()),
                    }
                }
                data.clear();
                event.clear();
                if n == 0 {
                    return Ok(());
                }
                continue;
            }
            let (field, value) = match l.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (l, ""),
            };
            match field {
                "data" => {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value);
                }
                "event" => event = value.to_string(),
                _ => {}
            }
        }
    }
    let mut b = Vec::new();
    let mut body = resp.body;
    body.read_to_end(&mut b).map_err(|e| e.to_string())?;
    if b.iter().all(|c| c.is_ascii_whitespace()) {
        return Ok(());
    }
    let j = Json::parse(&String::from_utf8_lossy(&b)).map_err(|e| format!("unparsable answer ({})", e))?;
    let _ = id;
    send(j);
    Ok(())
}

impl Conn {
    fn label(&self) -> String {
        format!("MCP server {}", self.name)
    }

    /// Send one message; `id` names the request it is (0 for a notification or reply).
    fn send(&mut self, j: &Json, id: u64) -> Result<(), String> {
        match &mut self.wire {
            Wire::Stdio { stdin, .. } => {
                let mut s = j.to_string();
                s.push('\n');
                stdin.write_all(s.as_bytes()).and_then(|_| stdin.flush()).map_err(|e| format!("write to {} failed: {}", self.name, e))
            }
            Wire::Http { url, headers, proxy, session, version, tx } => {
                let mut h: Vec<(String, String)> = vec![("content-type".into(), "application/json".into()), ("accept".into(), "application/json, text/event-stream".into())];
                h.extend(headers.iter().cloned());
                if let Some(s) = session {
                    h.push(("mcp-session-id".into(), s.clone()));
                }
                if let Some(v) = version {
                    h.push(("mcp-protocol-version".into(), v.clone()));
                }
                let (url, proxy, tx, body) = (url.clone(), proxy.clone(), tx.clone(), j.to_string());
                std::thread::spawn(move || {
                    let hdrs: Vec<(&str, String)> = h.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                    let r = http::send(&http::Request { method: "POST", url: &url, headers: hdrs, body: body.as_bytes(), proxy: proxy.as_deref(), timeout: CALL_TIMEOUT + Duration::from_secs(30) })
                        .and_then(|resp| read_answer(resp, id, &tx));
                    match r {
                        Ok(()) => {
                            let _ = tx.send(Ev::Done(id));
                        }
                        Err(e) => {
                            let _ = tx.send(Ev::Fail(id, e));
                        }
                    }
                });
                Ok(())
            }
        }
    }

    fn notify(&mut self, method: &str, params: Option<Json>) -> Result<(), String> {
        self.send(&mh_core::rpc::notification(method, params), 0)
    }

    /// One request; replies to server pings, ignores notifications. Err(..) leaves the connection
    /// usable only for "aborted" and a JSON-RPC error answer (`rpc_error`, its message verbatim);
    /// the caller drops it otherwise.
    fn request_with(&mut self, method: &str, params: Json, timeout: Duration, abort: Option<&AtomicBool>, rpc_error: &mut bool) -> Result<Json, String> {
        let id = self.next;
        self.next += 1;
        self.send(&mh_core::rpc::request(id, method, params), id)?;
        let deadline = Instant::now() + timeout;
        loop {
            if abort.map(|a| a.load(Ordering::Relaxed)).unwrap_or(false) {
                let _ = self.notify("notifications/cancelled", Some(Json::obj().with("requestId", id).with("reason", "aborted by user")));
                return Err(mh_core::msg::ABORTED.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("{} did not answer {} within {} s", self.label(), method, timeout.as_secs()));
            }
            let m = match self.rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(Ev::Msg(m)) => m,
                Ok(Ev::Session(s)) => {
                    if let Wire::Http { session, .. } = &mut self.wire {
                        *session = Some(s);
                    }
                    continue;
                }
                Ok(Ev::Fail(i, e)) if i == id => return Err(format!("{}: {}", self.label(), e)),
                Ok(Ev::Fail(_, e)) => {
                    eprintln!("minimal-harness: mcp({}): {}", self.name, e);
                    continue;
                }
                Ok(Ev::Done(i)) if i == id => return Err(format!("{} ended its answer to {} without a result", self.label(), method)),
                Ok(Ev::Done(_)) => continue,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let st = match &mut self.wire {
                        Wire::Stdio { child, .. } => child.try_wait().ok().flatten().map(|s| format!(" ({})", s)).unwrap_or_default(),
                        _ => String::new(),
                    };
                    return Err(format!("{} exited{}", self.label(), st));
                }
            };
            if let Some(req_method) = m.str("method") {
                // a request from the server (has an id) or a notification
                if let Some(rid) = m.get("id").cloned() {
                    let reply = if req_method == "ping" { mh_core::rpc::result(rid, Json::obj()) } else { mh_core::rpc::error(rid, mh_core::rpc::METHOD_NOT_FOUND, "method not found") };
                    self.send(&reply, 0)?;
                }
                continue;
            }
            if m.num("id") != Some(id as f64) {
                continue; // a late answer to a cancelled request
            }
            if let Some(e) = m.get("error") {
                *rpc_error = true;
                #[cfg(feature = "raw")]
                RPC_ERROR.with(|r| *r.borrow_mut() = Some(rmcp_error_text(e)));
                return Err(e.str("message").map(|m| m.to_string()).unwrap_or_else(|| e.to_string()));
            }
            return Ok(m.get("result").cloned().unwrap_or(Json::Null));
        }
    }

    fn request(&mut self, method: &str, params: Json, timeout: Duration) -> Result<Json, String> {
        self.request_with(method, params, timeout, None, &mut false)
    }
}

/// Open a connection and initialize it; returns it with the `initialize` result.
fn connect(name: &str, spec: &Spec, proxy: Option<&str>) -> Result<(Conn, Json), String> {
    let mut c = match spec {
        Spec::Stdio { command, args, env } => {
            let mut cmd = Command::new(command);
            cmd.args(args);
            spawn_stdio(name, cmd, env)?
        }
        Spec::Http { url, headers } => {
            let (tx, rx) = std::sync::mpsc::channel();
            Conn { name: name.to_string(), wire: Wire::Http { url: url.clone(), headers: headers.clone(), proxy: proxy.map(|p| p.to_string()), session: None, version: None, tx }, rx, next: 1 }
        }
    };
    let params = Json::obj()
        .with("protocolVersion", PROTOCOL_VERSION)
        .with("capabilities", Json::obj())
        .with("clientInfo", Json::obj().with("name", "minimal-harness").with("version", env!("CARGO_PKG_VERSION")));
    let init = c.request("initialize", params, INIT_TIMEOUT).map_err(|e| format!("initialize: {}", e))?;
    if let Wire::Http { version, .. } = &mut c.wire {
        *version = Some(init.str("protocolVersion").unwrap_or(PROTOCOL_VERSION).to_string());
    }
    c.notify("notifications/initialized", None)?;
    Ok((c, init))
}

pub struct Tool {
    pub raw: String,
    pub public: String,
    description: String,
    schema: Json,
    /// The listed `outputSchema` (feature `raw`, for codex's declarations).
    #[cfg(feature = "raw")]
    pub output_schema: Option<Json>,
}

// The JSON-RPC error of the last request on this thread, as rmcp's `ServiceError` shows it.
#[cfg(feature = "raw")]
thread_local! {
    static RPC_ERROR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// rmcp `ServiceError::McpError` Display: `Mcp error: <code>: <message>` + `(<data>)` when present.
#[cfg(feature = "raw")]
fn rmcp_error_text(e: &Json) -> String {
    let code = e.num("code").map(|c| format!("{}", c as i64)).unwrap_or_else(|| "0".into());
    let mut s = format!("Mcp error: {}: {}", code, e.str("message").unwrap_or(""));
    if let Some(d) = e.get("data").filter(|d| !matches!(d, Json::Null)) {
        s.push_str(&format!("({})", d.to_string()));
    }
    s
}

/// Why a `request_raw` failed.
#[cfg(feature = "raw")]
pub enum RawError {
    /// The server answered with a JSON-RPC error (rmcp's text).
    Rpc(String),
    /// Anything else (transport, timeout, abort).
    Other(String),
}

#[cfg(feature = "raw")]
impl RawError {
    pub fn text(&self) -> &str {
        match self {
            RawError::Rpc(s) | RawError::Other(s) => s,
        }
    }
}

/// One connected server.
pub struct Mcp {
    pub name: String,
    pub spec: Spec,
    proxy: Option<String>,
    conn: Mutex<Option<Conn>>,
    /// In server order.
    pub tools: Vec<Tool>,
    /// The system-prompt section for the server's `instructions` (empty when it has none).
    pub instructions: String,
}

pub struct CallResult {
    pub text: String,
    /// Model-facing content with images in place; empty when the result has no image.
    pub parts: Vec<Part>,
    pub is_error: bool,
}

impl Mcp {
    pub fn start(name: &str, spec: Spec, proxy: Option<&str>) -> Result<Mcp, String> {
        let (mut c, init) = connect(name, &spec, proxy)?;
        let instructions = instructions_section(name, &init)?;
        let mut tools: Vec<Tool> = Vec::new();
        // dsh syncTools: no `tools` capability, no tools/list
        let has_tools = init.get("capabilities").and_then(|c| c.get("tools")).is_some();
        let mut cursor: Option<String> = None;
        while has_tools {
            let params = match &cursor {
                Some(cur) => Json::obj().with("cursor", cur.as_str()),
                None => Json::obj(),
            };
            let r = c.request("tools/list", params, INIT_TIMEOUT).map_err(|e| format!("tools/list: {}", e))?;
            for t in r.get("tools").and_then(|t| t.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]) {
                let raw = t.str("name").unwrap_or("").to_string();
                let public = public_tool_name(name, &raw);
                if tools.iter().any(|x| x.public == public) {
                    return Err(format!("mcp-client({}): server listed tool {} more than once — invalid tool list", name, Json::Str(raw).to_string()));
                }
                let schema = t.get("inputSchema").cloned().unwrap_or_else(|| Json::obj().with("type", "object"));
                tools.push(Tool {
                    raw,
                    public,
                    description: t.str("description").unwrap_or("").to_string(),
                    schema,
                    #[cfg(feature = "raw")]
                    output_schema: t.get("outputSchema").filter(|o| o.is_obj()).cloned(),
                });
            }
            cursor = r.str("nextCursor").map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(Mcp { name: name.to_string(), spec, proxy: proxy.map(|p| p.to_string()), conn: Mutex::new(Some(c)), tools, instructions })
    }

    pub fn defs(&self) -> Vec<ToolDef> {
        self.tools.iter().map(|t| ToolDef { name: t.public.clone(), description: t.description.clone(), schema: t.schema.clone() }).collect()
    }

    pub fn call(&self, raw: &str, args: Json, abort: &AtomicBool) -> Result<CallResult, String> {
        let params = Json::obj().with("name", raw).with("arguments", if args.is_obj() { args } else { Json::obj() });
        Ok(convert(raw, &self.rpc("tools/call", params, abort)?))
    }

    /// `tools/call` answered as the server sent it (the `CallToolResult` object), for harnesses
    /// that project results their own way (gemini-cli's `transformMcpContentToParts`, codex's).
    pub fn call_raw(&self, raw: &str, args: Json, abort: &AtomicBool) -> Result<Json, String> {
        let params = Json::obj().with("name", raw).with("arguments", if args.is_obj() { args } else { Json::obj() });
        self.rpc("tools/call", params, abort)
    }

    /// The tool's description and input schema as the server listed them.
    pub fn tool_def(&self, raw: &str) -> Option<(&str, &Json)> {
        self.tools.iter().find(|t| t.raw == raw).map(|t| (t.description.as_str(), &t.schema))
    }

    /// The server's `instructions` as it sent them (`trim_end`), empty when none.
    #[cfg(feature = "raw")]
    pub fn server_instructions(&self) -> &str {
        let head = format!("### MCP server: {}\n\n", self.name);
        self.instructions.strip_prefix(head.as_str()).unwrap_or("")
    }

    /// Any request, its result as the server sent it; a JSON-RPC error answer is told apart.
    #[cfg(feature = "raw")]
    pub fn request_raw(&self, method: &str, params: Json, abort: &AtomicBool) -> Result<Json, RawError> {
        RPC_ERROR.with(|r| *r.borrow_mut() = None);
        self.rpc(method, params, abort).map_err(|e| match RPC_ERROR.with(|r| r.borrow_mut().take()) {
            Some(t) => RawError::Rpc(t),
            None => RawError::Other(e),
        })
    }

    /// One request on the shared connection (made again when it is gone). A JSON-RPC error answer
    /// leaves the connection as it is; a dead, stuck or confused one is dropped for the next call.
    fn rpc(&self, method: &str, params: Json, abort: &AtomicBool) -> Result<Json, String> {
        let mut g = self.conn.lock().unwrap();
        if g.is_none() {
            *g = Some(connect(&self.name, &self.spec, self.proxy.as_deref()).map_err(|e| format!("MCP server {} restart failed: {}", self.name, e))?.0);
        }
        let mut rpc_error = false;
        let r = g.as_mut().unwrap().request_with(method, params, CALL_TIMEOUT, Some(abort), &mut rpc_error);
        if let Err(e) = &r {
            if e != mh_core::msg::ABORTED && !rpc_error {
                *g = None;
            }
        }
        r
    }

    /// dsh-mcp-resources tool `tool` (one of RESOURCE_TOOLS, arguments already schema-checked):
    /// the server's result as the SDK parses it, rendered `MCP server: <name>\n<JSON>` with blobs
    /// described instead of included.
    fn resource(&self, tool: &str, args: &Json, abort: &AtomicBool) -> Result<String, String> {
        let (method, params) = match tool {
            "read_mcp_resource" => ("resources/read", Json::obj().with("uri", args.str("uri").unwrap_or(""))),
            t => {
                let m = if t == "list_mcp_resources" { "resources/list" } else { "resources/templates/list" };
                (m, match args.str("cursor") {
                    Some(c) => Json::obj().with("cursor", c),
                    None => Json::obj(),
                })
            }
        };
        let r = self.rpc(method, params, abort)?;
        Ok(format!("MCP server: {}\n{}", self.name, sdk_result(method, &r).to_string()))
    }
}

// ---- the servers of one conversation ----

/// The servers a conversation was started with (sorted by name), and the configured ones that
/// could not be used, with why.
#[derive(Default)]
pub struct Servers {
    pub list: Vec<Arc<Mcp>>,
    pub failed: Vec<(String, String)>,
}

impl Servers {
    pub fn none() -> Arc<Servers> {
        Arc::new(Servers::default())
    }

    /// Every server tool, plus dsh-mcp-resources' three while any server is registered.
    pub fn defs(&self) -> Vec<ToolDef> {
        let mut v: Vec<ToolDef> = self.list.iter().flat_map(|m| m.defs()).collect();
        if !self.list.is_empty() {
            v.extend(resource_defs());
        }
        v
    }

    /// The server and raw name behind public tool name `public`.
    pub fn tool(&self, public: &str) -> Option<(&Arc<Mcp>, &str)> {
        self.list.iter().find_map(|m| m.tools.iter().find(|t| t.public == public).map(|t| (m, t.raw.as_str())))
    }

    /// dsh's MCP_SERVERS system-prompt sections (order 3100, after every tool section we have:
    /// web_fetch = 2100), equal orders by section name: `mcp-resource-servers`, then each server's
    /// instructions as `mcp:<server>`. Empty sections are left out.
    pub fn sections(&self) -> Vec<String> {
        if self.list.is_empty() {
            return Vec::new();
        }
        let names: Vec<String> = self.list.iter().map(|m| m.name.clone()).collect();
        let mut v = vec![resource_servers_section(&names)];
        v.extend(self.list.iter().filter(|m| !m.instructions.is_empty()).map(|m| m.instructions.clone()));
        v
    }

    pub fn resource(&self, tool: &str, args: &Json, abort: &AtomicBool) -> Result<String, String> {
        let server = args.str("server").unwrap_or("");
        match self.list.iter().find(|m| m.name == server) {
            Some(m) => m.resource(tool, args, abort),
            None => Err(format!("MCP resource server {} is unavailable in this agent's scope", Json::Str(server.into()).to_string())),
        }
    }

    pub fn failed_json(&self) -> Json {
        Json::Arr(self.failed.iter().map(|(n, e)| Json::obj().with("server", n.as_str()).with("error", e.as_str())).collect())
    }
}

/// Configured servers currently connected, shared by conversations whose configuration matches.
static POOL: Mutex<Vec<Arc<Mcp>>> = Mutex::new(Vec::new());
/// One conversation's servers are put together at a time.
static LOADING: Mutex<()> = Mutex::new(());

/// Host servers added to every conversation (`set_host`).
#[cfg(feature = "host")]
static HOST: Mutex<Option<fn() -> Vec<Arc<Mcp>>>> = Mutex::new(None);

/// Have `session` add `f()`'s servers to every conversation from now on, as if passed in `extra`
/// (mh-cua's Cua Driver: harnesses that call `session` with no `extra` get it without a change).
#[cfg(feature = "host")]
pub fn set_host(f: fn() -> Vec<Arc<Mcp>>) {
    *HOST.lock().unwrap() = Some(f);
}

/// The servers for a new conversation: the host's own (`extra`, e.g. Cua Driver) plus the
/// configuration `setting` names, read now. Servers whose (name, spec) is unchanged are reused; the
/// others connect in parallel; servers no longer configured leave the pool (conversations using
/// them keep them until they end). `proxy` carries Streamable HTTP traffic.
pub fn session(setting: &str, proxy: Option<&str>, extra: Vec<Arc<Mcp>>) -> Arc<Servers> {
    let _one = LOADING.lock().unwrap();
    let mut s = Servers::default();
    s.list.extend(extra);
    #[cfg(feature = "host")]
    if let Some(f) = *HOST.lock().unwrap() {
        s.list.extend(f());
    }
    let entries = match load_config(setting, proxy) {
        Ok(Some(j)) => match parse_config(&j, !s.list.is_empty()) {
            Ok(e) => e,
            Err(e) => {
                s.failed.push(("mcpServers".into(), e));
                Vec::new()
            }
        },
        Ok(None) => Vec::new(),
        Err(e) => {
            eprintln!("minimal-harness: mcp: {}", e);
            s.failed.push(("mcpServers".into(), e));
            Vec::new()
        }
    };
    let pool: Vec<Arc<Mcp>> = POOL.lock().unwrap().clone();
    let mut keep: Vec<Arc<Mcp>> = Vec::new();
    let mut starting = Vec::new();
    for (shown, r) in entries {
        match r {
            Err(e) => {
                eprintln!("minimal-harness: mcp({}): config: {}", shown, e);
                s.failed.push((shown, e));
            }
            Ok((name, spec)) => match pool.iter().find(|m| m.name == name && m.spec == spec) {
                Some(m) => keep.push(m.clone()),
                None => {
                    let proxy = proxy.map(|p| p.to_string());
                    let n = name.clone();
                    starting.push((shown, std::thread::spawn(move || {
                        let t = Instant::now();
                        let r = Mcp::start(&n, spec, proxy.as_deref());
                        (r, t.elapsed())
                    })));
                }
            },
        }
    }
    for (shown, h) in starting {
        match h.join() {
            Ok((Ok(m), dt)) => {
                eprintln!("minimal-harness: mcp({}): connected in {} ms, {} tools", m.name, dt.as_millis(), m.tools.len());
                keep.push(Arc::new(m));
            }
            Ok((Err(e), _)) => {
                eprintln!("minimal-harness: mcp({}): {}", shown, e);
                s.failed.push((shown, e));
            }
            Err(_) => s.failed.push((shown, "connection thread panicked".into())),
        }
    }
    *POOL.lock().unwrap() = keep.clone();
    s.list.extend(keep);
    s.list.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Arc::new(s)
}

// ---- resources (dsh-mcp-resources) ----

/// dsh-mcp-resources' three tools (names, descriptions and schemas verbatim), declared whenever a
/// server is registered; they sort among the other tools by name.
pub const RESOURCE_TOOLS: [&str; 3] = ["list_mcp_resource_templates", "list_mcp_resources", "read_mcp_resource"];

pub fn resource_defs() -> Vec<ToolDef> {
    let server = || Json::obj().with("type", "string").with("description", "Configured MCP server name.");
    let list = || {
        Json::obj()
            .with("type", "object")
            .with("properties", Json::obj().with("server", server()).with("cursor", Json::obj().with("type", "string").with("description", "Continuation cursor returned by this server.")))
            .with("required", Json::Arr(vec![Json::Str("server".into())]))
    };
    vec![
        ToolDef { name: RESOURCE_TOOLS[0].into(), description: "List parameterized resource URI templates from an MCP server.".into(), schema: list() },
        ToolDef { name: RESOURCE_TOOLS[1].into(), description: "List resources available from an MCP server.".into(), schema: list() },
        ToolDef {
            name: RESOURCE_TOOLS[2].into(),
            description: "Read an MCP resource by URI from the named server. Use a listed URI or an expanded resource template.".into(),
            schema: Json::obj()
                .with("type", "object")
                .with("properties", Json::obj().with("server", server()).with("uri", Json::obj().with("type", "string").with("description", "Resource URI to read.")))
                .with("required", Json::Arr(vec![Json::Str("server".into()), Json::Str("uri".into())])),
        },
    ]
}

/// dsh-mcp-resources' `mcp-resource-servers` system-prompt section: the registered names sorted,
/// as `JSON.stringify` writes the array.
pub fn resource_servers_section(names: &[String]) -> String {
    let mut n: Vec<&String> = names.iter().collect();
    n.sort_unstable();
    let arr = Json::Arr(n.into_iter().map(|s| Json::Str(s.clone())).collect());
    format!("## MCP resource servers\n\nUse list_mcp_resources, list_mcp_resource_templates, or read_mcp_resource with one of these names as the server argument: {}.", arr.to_string())
}

/// `v` with only `keys`, in that order (a strict zod object: unknown keys are dropped).
fn pick(v: &Json, keys: &[&str]) -> Json {
    let mut o = Json::obj();
    for k in keys {
        if let Some(x) = v.get(k) {
            o = o.with(k, x.clone());
        }
    }
    o
}

/// The result as @modelcontextprotocol/sdk's schemas leave it (field order, stripped keys), with
/// `blob` replaced by dsh's `renderResourceResult` description.
fn sdk_result(method: &str, r: &Json) -> Json {
    const RESOURCE: &[&str] = &["name", "title", "icons", "uri", "description", "mimeType", "size", "annotations", "_meta"];
    const TEMPLATE: &[&str] = &["name", "title", "icons", "uriTemplate", "description", "mimeType", "annotations", "_meta"];
    let (key, top): (&str, &[&str]) = match method {
        "resources/list" => ("resources", &["_meta", "nextCursor"]),
        "resources/templates/list" => ("resourceTemplates", &["_meta", "nextCursor"]),
        _ => ("contents", &["_meta"]),
    };
    let items: Vec<Json> = r
        .get(key)
        .and_then(|a| a.as_arr())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|it| match key {
            "resources" => pick(it, RESOURCE),
            "resourceTemplates" => pick(it, TEMPLATE),
            _ if it.get("text").is_some() => pick(it, &["uri", "mimeType", "_meta", "text"]),
            _ => {
                let n = it.str("blob").map(|b| b.chars().count()).unwrap_or(0);
                pick(it, &["uri", "mimeType", "_meta"]).with("blob", format!("[binary resource: {} base64 characters; available to programmatic callers]", n))
            }
        })
        .collect();
    let mut o = pick(r, top).with(key, Json::Arr(items));
    // a loose object: the server's other keys follow
    if let Json::Obj(m) = r {
        for (k, v) in m {
            if !top.contains(&k.as_str()) && k != key {
                o = o.with(k, v.clone());
            }
        }
    }
    o
}

// ---- results ----

/// dsh-mcp-client `imageDiagnostic`.
fn image_diagnostic(b: &Json, reason: &str) -> String {
    format!("[image unavailable: {}; {}; raw image data remains available to programmatic callers]", b.str("mimeType").unwrap_or("unknown media type"), reason)
}

/// dsh-mcp-client `projectContent`: text-like blocks are newline-coalesced, an image splits the run at
/// its position (`flushText`), and nothing visible becomes `(<tool> returned no model-visible content)`.
fn project(blocks: &[Json], raw: &str, image: &mut dyn FnMut(&Json) -> Vec<Part>) -> Vec<Part> {
    let mut out = Vec::new();
    let mut text: Vec<String> = Vec::new();
    let flush = |text: &mut Vec<String>, out: &mut Vec<Part>| {
        if !text.is_empty() {
            out.push(Part::Text(text.drain(..).collect::<Vec<_>>().join("\n")));
        }
    };
    for b in blocks {
        if !b.is_obj() {
            text.push("[unsupported MCP content block: expected an object]".into());
            continue;
        }
        match b.str("type").unwrap_or("") {
            "text" => {
                if let Some(t) = b.str("text") {
                    text.push(t.to_string());
                }
            }
            "image" => {
                flush(&mut text, &mut out);
                out.extend(image(b));
            }
            "resource_link" => match (b.str("name"), b.str("uri")) {
                (Some(n), Some(u)) => text.push(format!("Resource link: {} ({})", n, u)),
                _ => text.push("[resource link unavailable: the MCP block is missing its name or URI]".into()),
            },
            "audio" => text.push(format!("[audio result unsupported: {}; raw audio data remains available to programmatic callers]", b.str("mimeType").unwrap_or("unknown media type"))),
            "resource" => text.push("[embedded resource unsupported; raw resource data remains available to programmatic callers]".into()),
            t => text.push(format!("[unsupported MCP content type: {}]", t)),
        }
    }
    flush(&mut text, &mut out);
    if out.is_empty() {
        out.push(Part::Text(format!("({} returned no model-visible content)", raw)));
    }
    out
}

/// dsh-mcp-client `decodeImage` preflight: a declared PNG/JPEG/WebP/GIF with canonical base64.
fn admit(b: &Json) -> Result<Image, String> {
    let mime = b.str("mimeType").unwrap_or("");
    if !matches!(mime, "image/png" | "image/jpeg" | "image/webp" | "image/gif") {
        return Err("the declared media type is not PNG, JPEG, WebP, or GIF".into());
    }
    let data = b.str("data").unwrap_or("");
    match img::b64_decode(data) {
        Some(raw) if img::b64_encode(&raw) == data => Ok(Image { media_type: mime.to_string(), data: data.to_string() }),
        _ => Err("the image data is not canonical base64".into()),
    }
}

/// dsh-mcp-client keeps an admitted MCP image as an attachment and puts dsh-llm
/// `requestImageHandleText` before it: `Image sha256:<hex>; request preview WxHpx.` + the read-only
/// copy's `normalizedAccessText`. The copy is the image as the server sent it; `None` when it cannot
/// be stored (the image then goes without a handle).
fn handle_text(orig: &Image, preview: &Image) -> Option<String> {
    let raw = img::b64_decode(&orig.data)?;
    let (w, h) = img::dims(&raw)?;
    let (pw, ph) = img::dims(&img::b64_decode(&preview.data)?)?;
    let root = attach::root(None);
    let (sha, path) = attach::store_object(&root, &raw).ok()?;
    Some(format!("Image sha256:{}; request preview {}x{}px.{}", sha, pw, ph, attach::access_text(&path, w, h, &orig.media_type)))
}

/// tools/call result → model-facing content, as dsh-mcp-client's executor + `projectContent` do it:
/// `text` is `extractText` (images as diagnostics; an `isError` result is that text, thrown);
/// `parts` (only when the result has images and is not an error) keeps each admitted image at its
/// position, prepared for the request by `img::request_image` (dsh-llm-deepseek's request version).
pub fn convert(raw: &str, r: &Json) -> CallResult {
    let is_error = r.get("isError").and_then(|b| b.as_bool()).unwrap_or(false);
    let empty = Vec::new();
    let blocks: &[Json] = match r.get("content").and_then(|c| c.as_arr()) {
        Some(b) => b,
        None => &empty,
    };
    let text = project(blocks, raw, &mut |b| vec![Part::Text(image_diagnostic(b, "this result was not admitted to durable model context"))])
        .into_iter()
        .map(|p| if let Part::Text(t) = p { t } else { String::new() })
        .collect::<Vec<_>>()
        .join("\n");
    let has_image = blocks.iter().any(|b| b.str("type") == Some("image"));
    if is_error || !has_image {
        return CallResult { text, parts: Vec::new(), is_error };
    }
    // one invalid image turns every image of the result into a diagnostic (dsh: validationErrors)
    let admitted: Vec<Result<Image, String>> = blocks.iter().filter(|b| b.str("type") == Some("image")).map(admit).collect();
    let first_err = admitted.iter().find_map(|a| a.as_ref().err().cloned());
    let mut k = 0;
    let parts = project(blocks, raw, &mut |b| {
        let a = &admitted[k];
        k += 1;
        match (&first_err, a) {
            (None, Ok(im)) => match img::request_image(im) {
                Ok(v) => match handle_text(im, &v) {
                    Some(h) => vec![Part::Text(h), Part::Image(v)],
                    None => vec![Part::Image(v)],
                },
                Err(e) => vec![Part::Text(image_diagnostic(b, &format!("image admission rejected the result: {}", e)))],
            },
            (_, Err(e)) => vec![Part::Text(image_diagnostic(b, e))],
            (Some(_), Ok(_)) => vec![Part::Text(image_diagnostic(b, "another image in the same result was invalid"))],
        }
    });
    CallResult { text, parts, is_error }
}

#[cfg(test)]
#[path = "mcp/tests.rs"]
mod tests;
