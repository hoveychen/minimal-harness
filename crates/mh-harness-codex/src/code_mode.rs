//! Code mode (codex rust-v0.177.4 `core/src/tools/code_mode/`, `code-mode-runtime/`): the model
//! writes JavaScript for the `exec` tool; it runs as an async module in a fresh QuickJS context
//! (codex: a fresh V8 isolate) on its own thread — a *cell* — with the nested tools on `tools`,
//! the helpers `text`, `image`, `notify`, `store`/`load`, `setTimeout`, `yield_control`, `exit`, ….
//!
//! An observation (`exec`, then `wait`) blocks until the cell finishes, asks to yield, or the yield
//! time runs out, and answers with a header item (`Script completed|failed|terminated` or
//! `Script running with cell ID n`, `Wall time x.x seconds`, `Output:`) followed by the items the
//! script produced since the previous observation, truncated like codex's `formatted_output`.
//! Cell ids count from 1 per session; stored values are committed to the session when a cell ends
//! (completed or failed); `notify` items are injected after the step's outputs while a turn runs.

use crate::exec::{self, Exec, TruncationPolicy};
use crate::mcp;
use crate::wire;
use mh_core::json::Json;
use mh_quickjs::{Js, Ret, State};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// `DEFAULT_CODE_MODE_EXEC_YIELD_TIME_MS` (core config).
pub const DEFAULT_EXEC_YIELD_TIME_MS: u64 = 30_000;
/// `DEFAULT_WAIT_YIELD_TIME_MS`.
pub const DEFAULT_WAIT_YIELD_TIME_MS: u64 = 10_000;
/// `DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL`.
pub const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
/// Tool outputs and notifications enter history truncated to the model policy (10 000 tokens)
/// plus the 20 % serialization allowance (core/src/context_manager/history.rs
/// `record_item_with_metadata`, utils/output-truncation `with_serialization_allowance`): an exec
/// with a larger `max_output_tokens` pragma is still cut to this in the request.
const HISTORY_TOKENS: usize = 12_000;
const PRAGMA_PREFIX: &str = "// @exec:";
const MAX_JS_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
const POLL: Duration = Duration::from_millis(50);

/// The JavaScript run before every cell (`globals.rs`, `callbacks.rs`, `value.rs`, `timers.rs`).
pub const PRELUDE: &str = include_str!("prelude.js");

#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Completed,
    Failed,
    Terminated,
}

#[derive(Default)]
struct CellSt {
    /// Output items since the previous observation.
    items: Vec<Json>,
    /// Items handed over by `yield_control()` while an observer waited.
    yielded: Option<Vec<Json>>,
    end: Option<End>,
    observing: bool,
}

struct Cell {
    id: String,
    call_id: String,
    st: Mutex<CellSt>,
    cv: Condvar,
    interrupt: Arc<AtomicI32>,
    /// Cancels the cell's nested tool calls.
    abort: Arc<AtomicBool>,
}

impl Cell {
    fn lock(&self) -> std::sync::MutexGuard<'_, CellSt> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, it: Json) {
        let mut st = self.lock();
        if st.end.is_none() {
            st.items.push(it);
        }
    }

    /// Stop the script and its nested calls.
    fn stop(&self) {
        mh_quickjs::interrupt(&self.interrupt);
        self.abort.store(true, Ordering::Relaxed);
    }
}

/// Session-wide code mode state.
pub struct CodeMode {
    pub exec: Arc<Exec>,
    cwd: PathBuf,
    store: Mutex<HashMap<String, String>>,
    notifies: Mutex<Vec<Json>>,
    /// A turn is running (notifications are injected only then).
    active: AtomicBool,
    /// Nested tools: parallel ones share it, the others take it exclusively.
    lock: RwLock<()>,
    next_cell: AtomicU64,
    cells: Mutex<HashMap<String, Arc<Cell>>>,
    servers: Arc<mh_mcp::Servers>,
    mcp: mcp::Catalog,
    /// `[global name, kind, ALL_TOOLS description, name in argument errors]` rows, sorted.
    table: String,
}

/// What a top-level call produced: the `output` of its `*_call_output` item, the text for the UI,
/// whether it failed.
pub struct Out {
    pub output: Json,
    pub text: String,
    pub is_error: bool,
}

impl Out {
    pub fn text(s: String, is_error: bool) -> Out {
        Out { output: Json::Str(s.clone()), text: s, is_error }
    }
}

fn input_image(url: &str, detail: &str) -> Json {
    Json::obj().with("type", "input_image").with("image_url", url).with("detail", detail)
}

fn text_of(it: &Json) -> Option<&str> {
    if it.str("type") == Some("input_text") {
        it.str("text")
    } else {
        None
    }
}

/// `formatted_output` (utils/output-truncation): all-text items within the byte budget pass
/// through; over it they are joined by `\n` into one truncated item with the warning header; any
/// image switches to the per-item path.
pub fn formatted_output(items: Vec<Json>, max_tokens: usize) -> Vec<Json> {
    let policy = TruncationPolicy::Tokens(max_tokens);
    let mut combined_len = 0usize;
    for it in &items {
        match text_of(it) {
            Some(t) => combined_len += usize::from(combined_len != 0) + t.len(),
            None => return truncate_items(items, max_tokens),
        }
    }
    if combined_len <= policy.byte_budget() {
        return items;
    }
    let mut combined = String::with_capacity(combined_len);
    for it in &items {
        if let Some(t) = text_of(it) {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(t);
        }
    }
    let header = format!("Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n", exec::approx_token_count(&combined), combined.lines().count());
    vec![wire::input_text(&(header + &exec::truncate_text(&combined, policy)))]
}

/// `truncate_output_items`: text items spend the token budget in order (the one that overflows
/// is cut, later ones are counted as omitted), empty texts are dropped, images are kept.
fn truncate_items(items: Vec<Json>, max_tokens: usize) -> Vec<Json> {
    let mut remaining = max_tokens;
    let mut omitted = 0usize;
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        let Some(t) = text_of(&it) else {
            out.push(it);
            continue;
        };
        if t.is_empty() {
            continue;
        }
        if remaining == 0 {
            omitted += 1;
            continue;
        }
        let cost = exec::approx_token_count(t);
        if cost <= remaining {
            remaining -= cost;
            out.push(it);
        } else {
            let s = exec::truncate_text(t, TruncationPolicy::Tokens(remaining));
            if !s.is_empty() {
                out.push(wire::input_text(&s));
            }
            remaining = 0;
        }
    }
    if omitted > 0 {
        out.push(wire::input_text(&format!("[omitted {omitted} text items ...]")));
    }
    out
}

/// The header item and the rendered items; a lone header is sent as a plain string.
fn render(status: &str, items: Vec<Json>, max_tokens: usize, started: Instant) -> Out {
    let wall = (started.elapsed().as_secs_f32() * 10.0).round() / 10.0;
    let head = format!("{status}\nWall time {wall:.1} seconds\nOutput:\n");
    let items = formatted_output(items, max_tokens);
    let mut text = head.clone();
    for it in &items {
        if let Some(t) = text_of(it) {
            text.push_str(t);
            text.push('\n');
        }
    }
    let is_error = status == "Script failed";
    if items.is_empty() {
        return Out { output: Json::Str(head), text, is_error };
    }
    let mut all = Vec::with_capacity(items.len() + 1);
    all.push(wire::input_text(&head));
    all.extend(items);
    Out { output: Json::Arr(truncate_items(all, HISTORY_TOKENS)), text, is_error }
}

/// `parse_exec_source`: (code without the pragma line, yield_time_ms, max_output_tokens).
pub fn parse_exec_source(input: &str) -> Result<(String, Option<u64>, Option<usize>), String> {
    if input.trim().is_empty() {
        return Err("exec expects raw JavaScript source text (non-empty). Provide JS only, optionally with first-line `// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}`.".into());
    }
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let Some(pragma) = first.trim_start().strip_prefix(PRAGMA_PREFIX) else {
        return Ok((input.to_string(), None, None));
    };
    if rest.trim().is_empty() {
        return Err("exec pragma must be followed by JavaScript source on subsequent lines".into());
    }
    const SHAPE: &str = "exec pragma must be a JSON object with supported fields `yield_time_ms` and `max_output_tokens`";
    let directive = pragma.trim();
    if directive.is_empty() {
        return Err(SHAPE.into());
    }
    let v = Json::parse(directive).map_err(|e| format!("exec pragma must be valid JSON with supported fields `yield_time_ms` and `max_output_tokens`: {e}"))?;
    let Json::Obj(m) = &v else { return Err(SHAPE.into()) };
    if let Some((k, _)) = m.iter().find(|(k, _)| k != "yield_time_ms" && k != "max_output_tokens") {
        return Err(format!("exec pragma only supports `yield_time_ms` and `max_output_tokens`; got `{k}`"));
    }
    let field = |k: &str, exp: &str| -> Result<Option<f64>, String> {
        match v.get(k) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Num(n)) if n.fract() == 0.0 && *n >= 0.0 => {
                if *n > MAX_JS_SAFE_INTEGER {
                    Err(format!("exec pragma field `{k}` must be a non-negative safe integer"))
                } else {
                    Ok(Some(*n))
                }
            }
            Some(x) => Err(format!("exec pragma fields `yield_time_ms` and `max_output_tokens` must be non-negative safe integers: {}", exec::invalid_type(x, exp))),
        }
    };
    let y = field("yield_time_ms", "u64")?;
    let t = field("max_output_tokens", "usize")?;
    Ok((rest.to_string(), y.map(|n| n as u64), t.map(|n| n as usize)))
}

/// One `### \`name\`` section of the exec description per nested tool, sorted by name:
/// (name, freeform, description as `ALL_TOOLS` shows it).
fn builtin_table() -> &'static str {
    static T: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let tools = Json::parse(crate::prompt::CODE_MODE_TOOLS).unwrap_or(Json::Null);
        let desc = tools.as_arr().and_then(|a| a.first()).and_then(|ns| ns.get("tools")).and_then(|t| t.as_arr()).and_then(|t| t.iter().find(|t| t.str("name") == Some("exec"))).and_then(|t| t.str("description")).unwrap_or("").to_string();
        let mut out: Vec<(String, String)> = Vec::new();
        let mut ns = String::new();
        let mut cur: Option<(String, Vec<&str>)> = None;
        let mut lines = desc.lines().peekable();
        let flush = |cur: &mut Option<(String, Vec<&str>)>, ns: &str, out: &mut Vec<(String, String)>| {
            if let Some((name, body)) = cur.take() {
                let body = body.join("\n").trim_matches('\n').to_string();
                let body = match (ns.is_empty(), body.find("\n\nexec tool declaration:")) {
                    (false, Some(i)) => format!("{}\n\n{}{}", &body[..i], ns, &body[i..]),
                    _ => body,
                };
                out.push((name, body));
            }
        };
        while let Some(l) = lines.next() {
            if let Some(n) = l.strip_prefix("### `").and_then(|n| n.strip_suffix('`')) {
                flush(&mut cur, &ns, &mut out);
                cur = Some((n.to_string(), Vec::new()));
            } else if l.starts_with("## ") {
                flush(&mut cur, &ns, &mut out);
                ns = lines.next().unwrap_or("").to_string();
            } else if let Some((_, b)) = cur.as_mut() {
                b.push(l);
            }
        }
        flush(&mut cur, &ns, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|a, b| a.0 == b.0);
        let rows: Vec<Json> = out.into_iter().map(|(n, d)| Json::Arr(vec![Json::from(n.as_str()), Json::from(if d.contains("(input: string)") { "c" } else { "f" }), Json::from(d), Json::from(n.as_str())])).collect();
        Json::Arr(rows).to_string()
    })
}

fn parse_args(s: &str) -> Result<Json, String> {
    Json::parse(s).map_err(|e| format!("failed to parse function arguments: {e}"))
}

/// serde's `Option<String>` normalized like `normalize_optional_string` (trimmed, empty = None).
fn opt_str(args: &Json, raw: &str, k: &str) -> Result<Option<String>, String> {
    match args.get(k) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Str(s)) => Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty())),
        Some(v) => Err(exec::perr_raw(exec::invalid_type(v, "a string"), raw, Some(k))),
    }
}

/// The nested tools' table: the built-in ones plus the session's MCP tools, sorted by name.
fn tool_table(cat: &mcp::Catalog) -> String {
    let mut rows = match Json::parse(builtin_table()) {
        Ok(Json::Arr(r)) => r,
        _ => Vec::new(),
    };
    rows.extend(cat.tools.iter().map(|t| Json::Arr(vec![Json::from(t.js.as_str()), Json::from("f"), Json::from(t.description.as_str()), Json::from(t.shown.as_str())])));
    rows.sort_by(|a, b| {
        let n = |r: &Json| r.as_arr().and_then(|r| r.first()).and_then(|n| n.as_str()).unwrap_or("").to_string();
        n(a).cmp(&n(b))
    });
    Json::Arr(rows).to_string()
}

/// `list_mcp_resources` / `list_mcp_resource_templates` / `read_mcp_resource`.
fn mcp_resource(servers: &mh_mcp::Servers, name: &str, payload: &str, abort: &AtomicBool) -> Result<Json, String> {
    let args = parse_args(payload)?;
    if name == "read_mcp_resource" {
        for k in ["server", "uri"] {
            match args.get(k) {
                None => return Err(exec::perr_raw(format!("missing field `{k}`"), payload, None)),
                Some(Json::Str(_)) => {}
                Some(v) => return Err(exec::perr_raw(exec::invalid_type(v, "a string"), payload, Some(k))),
            }
        }
        let server = args.str("server").unwrap_or("").trim();
        if server.is_empty() {
            return Err("server must be provided".into());
        }
        let uri = args.str("uri").unwrap_or("").trim();
        if uri.is_empty() {
            return Err("uri must be provided".into());
        }
        return mcp::read(servers, server, uri, abort);
    }
    let server = opt_str(&args, payload, "server")?;
    let cursor = opt_str(&args, payload, "cursor")?;
    if server.is_none() && cursor.is_some() {
        return Err("cursor can only be used when a server is specified".into());
    }
    // a JSON string (`CodeModeToolResult::Json(Value::String(..))`)
    mcp::list(servers, name, server.as_deref(), cursor.as_deref(), abort)
}

fn sniff(b: &[u8]) -> bool {
    b.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10])
        || b.starts_with(&[255, 216, 255])
        || b.starts_with(b"GIF87a")
        || b.starts_with(b"GIF89a")
        || (b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP")
        || b.starts_with(b"BM")
}

pub fn b64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

/// `view_image` in code mode: `{image_url}` with the file's bytes as an octet-stream data URL.
fn view_image(payload: &str, cwd: &Path) -> Result<Json, String> {
    let args = parse_args(payload)?;
    let path = match args.get("path") {
        Some(Json::Str(p)) => p.clone(),
        None => return Err(exec::perr_raw("missing field `path`".into(), payload, None)),
        Some(v) => return Err(exec::perr_raw(exec::invalid_type(v, "a string"), payload, Some("path"))),
    };
    match args.get("detail") {
        None | Some(Json::Null) => {}
        Some(Json::Str(d)) if d == "high" || d == "original" => {}
        Some(d) => return Err(format!("view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `{}`", d.as_str().map(String::from).unwrap_or_else(|| d.to_string()))),
    }
    let p = cwd.join(&path);
    let shown = p.to_string_lossy().into_owned();
    let meta = std::fs::metadata(&p).map_err(|e| format!("unable to locate image at `{shown}`: {e}"))?;
    if !meta.is_file() {
        return Err(format!("image path `{shown}` is not a file"));
    }
    let bytes = std::fs::read(&p).map_err(|e| format!("unable to read image at `{shown}`: {e}"))?;
    if !sniff(&bytes) {
        return Err("unable to process image: invalid or unsupported image data".into());
    }
    Ok(Json::obj().with("image_url", format!("data:application/octet-stream;base64,{}", b64(&bytes))))
}

/// `clock__curr_time`: `{current_time: "YYYY-MM-DD HH:MM:SS UTC"}` (arguments are not read).
fn curr_time() -> Json {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let s = now.rem_euclid(86_400);
    Json::obj().with("current_time", format!("{} {:02}:{:02}:{:02} UTC", crate::prompt::utc_date(now), s / 3600, s / 60 % 60, s % 60))
}

/// Per-cell state the host callbacks and the event loop share (same thread).
struct Local {
    exited: bool,
    failed: Option<String>,
    timers: Vec<(Instant, u64)>,
    next_timer: u64,
    next_tool: u64,
    store: HashMap<String, String>,
    writes: Vec<(String, String)>,
}

struct CellHost {
    cm: Arc<CodeMode>,
    cell: Arc<Cell>,
    loc: Arc<Mutex<Local>>,
    tx: mpsc::Sender<(f64, String)>,
}

impl mh_quickjs::Host for CellHost {
    fn call(&mut self, op: i32, a: &str, b: &str) -> Ret {
        let mut l = self.loc.lock().unwrap_or_else(|e| e.into_inner());
        match op {
            // text
            0 if !l.exited => self.cell.push(wire::input_text(a)),
            // notify
            1 if !l.exited => self.cm.notify(&self.cell.call_id, a),
            // tools[a](b): resolves through `__settle(id, "1"+json | "0"+error)`
            2 => {
                let id = l.next_tool;
                l.next_tool += 1;
                let (cm, abort, tx, name, payload) = (self.cm.clone(), self.cell.abort.clone(), self.tx.clone(), a.to_string(), b.to_string());
                std::thread::spawn(move || {
                    let s = match cm.nested(&name, &payload, &abort) {
                        Ok(j) => format!("1{}", j.to_string()),
                        Err(e) => format!("0{e}"),
                    };
                    let _ = tx.send((id as f64, s));
                });
                return Ret::Num(id as f64);
            }
            // store / load
            3 => {
                l.store.insert(a.into(), b.into());
                l.writes.push((a.into(), b.into()));
            }
            4 => return l.store.get(a).map(|v| Ret::Str(v.clone())).unwrap_or(Ret::Undefined),
            // setTimeout(delay) / clearTimeout(id)
            5 => {
                let id = l.next_timer;
                l.next_timer += 1;
                let d = a.parse::<u64>().unwrap_or(0);
                l.timers.push((Instant::now() + Duration::from_millis(d), id));
                return Ret::Num(id as f64);
            }
            6 => {
                let id = a.parse::<f64>().unwrap_or(0.0) as u64;
                l.timers.retain(|t| t.1 != id);
            }
            // yield_control
            7 => {
                let mut st = self.cell.lock();
                if st.observing && st.yielded.is_none() && st.end.is_none() {
                    st.yielded = Some(std::mem::take(&mut st.items));
                    self.cell.cv.notify_all();
                }
            }
            // exit
            8 => {
                l.exited = true;
                mh_quickjs::interrupt(&self.cell.interrupt);
            }
            // image(url, detail)
            9 if !l.exited => self.cell.push(input_image(a, b)),
            // the cell failed with this error text
            10 if !l.exited && l.failed.is_none() => l.failed = Some(a.to_string()),
            20 => return Ret::Str(self.cm.table.clone()),
            _ => {}
        }
        Ret::Undefined
    }
}

impl CodeMode {
    pub fn new(exec: Arc<Exec>, cwd: &Path, servers: Arc<mh_mcp::Servers>) -> Arc<CodeMode> {
        let mcp = mcp::catalog(&servers);
        let table = tool_table(&mcp);
        Arc::new(CodeMode { exec, cwd: cwd.to_path_buf(), store: Mutex::new(HashMap::new()), notifies: Mutex::new(Vec::new()), active: AtomicBool::new(false), lock: RwLock::new(()), next_cell: AtomicU64::new(1), cells: Mutex::new(HashMap::new()), servers, mcp, table })
    }

    /// The `<tools>` fragment naming the deferred MCP namespaces (None without MCP tools).
    pub fn tools_fragment(&self) -> Option<&str> {
        self.mcp.fragment.as_deref()
    }

    /// Turn start/end: notifications are injected only while a turn runs.
    pub fn set_active(&self, on: bool) {
        self.active.store(on, Ordering::SeqCst);
    }

    fn notify(&self, call_id: &str, text: &str) {
        if !self.active.load(Ordering::SeqCst) || text.trim().is_empty() {
            return;
        }
        let it = Json::obj().with("type", "custom_tool_call_output").with("id", crate::ids::item("ctco")).with("call_id", call_id).with("name", "exec").with("output", exec::truncate_text(text, TruncationPolicy::Tokens(HISTORY_TOKENS)));
        self.notifies.lock().unwrap_or_else(|e| e.into_inner()).push(it);
    }

    /// Notification items queued since the last call.
    pub fn take_notifies(&self) -> Vec<Json> {
        std::mem::take(&mut *self.notifies.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Terminate every running cell (turn interrupted, session closed).
    pub fn terminate_all(&self) {
        let cells: Vec<Arc<Cell>> = self.cells.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, c)| c).collect();
        for c in cells {
            let mut st = c.lock();
            if st.end.is_none() {
                st.end = Some(End::Terminated);
            }
            c.stop();
            c.cv.notify_all();
        }
    }

    /// A nested tool call from a cell.
    fn nested(&self, name: &str, payload: &str, abort: &AtomicBool) -> Result<Json, String> {
        let shared = || self.lock.read().unwrap_or_else(|e| e.into_inner());
        let exclusive = || self.lock.write().unwrap_or_else(|e| e.into_inner());
        match name {
            "exec_command" => {
                let _g = shared();
                self.exec.exec_command(&parse_args(payload)?, &self.cwd, abort)
            }
            "write_stdin" => {
                let _g = exclusive();
                self.exec.write_stdin(&parse_args(payload)?, abort)
            }
            "apply_patch" => {
                let _g = exclusive();
                match crate::apply_patch::run(payload, &self.cwd) {
                    (_, true) => Ok(Json::obj()),
                    (t, false) => Err(t),
                }
            }
            "view_image" => {
                let _g = shared();
                view_image(payload, &self.cwd)
            }
            "clock__curr_time" => Ok(curr_time()),
            "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource" => mcp_resource(&self.servers, name, payload, abort),
            n => match self.mcp.tools.iter().find(|t| t.js == n) {
                // MCP tools are not parallel-safe in codex: they run exclusively
                Some(t) => {
                    let _g = exclusive();
                    mcp::call(t, payload, abort)
                }
                None => Err(format!("unsupported call: {n}")),
            },
        }
    }

    /// The `exec` tool: parse the pragma, start a cell, observe it.
    pub fn exec(self: &Arc<Self>, call_id: &str, source: &str, abort: &AtomicBool) -> Out {
        let started = Instant::now();
        let (code, yield_ms, max_tokens) = match parse_exec_source(source) {
            Ok(p) => p,
            Err(e) => return Out::text(e, true),
        };
        let id = self.next_cell.fetch_add(1, Ordering::SeqCst).to_string();
        let cell = Arc::new(Cell { id: id.clone(), call_id: call_id.into(), st: Mutex::new(CellSt { observing: true, ..Default::default() }), cv: Condvar::new(), interrupt: Arc::new(AtomicI32::new(0)), abort: Arc::new(AtomicBool::new(false)) });
        self.cells.lock().unwrap_or_else(|e| e.into_inner()).insert(id, cell.clone());
        let (cm, c) = (self.clone(), cell.clone());
        let spawned = std::thread::Builder::new().stack_size(16 << 20).spawn(move || run_cell(cm, c, code));
        if let Err(e) = spawned {
            finish(self, &cell, &Mutex::new(Vec::new()), End::Failed, Some(format!("failed to start the script: {e}")));
        }
        self.observe(&cell, yield_ms.unwrap_or(DEFAULT_EXEC_YIELD_TIME_MS), max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS), started, abort)
    }

    /// The `wait` tool (`ExecWaitArgs`).
    pub fn wait(&self, raw: &str, abort: &AtomicBool) -> Out {
        let started = Instant::now();
        let (cell_id, yield_ms, max_tokens, terminate) = match parse_wait(raw) {
            Ok(a) => a,
            Err(e) => return Out::text(e, true),
        };
        let max_tokens = max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        let cell = self.cells.lock().unwrap_or_else(|e| e.into_inner()).get(&cell_id).cloned();
        let Some(cell) = cell else {
            return render("Script failed", vec![wire::input_text(&format!("Script error:\nexec cell {cell_id} not found"))], max_tokens, started);
        };
        if !terminate {
            return self.observe(&cell, yield_ms, max_tokens, started, abort);
        }
        let (end, items) = {
            let mut st = cell.lock();
            if st.end.is_none() {
                st.end = Some(End::Terminated);
                cell.stop();
            }
            let mut items = st.yielded.take().unwrap_or_default();
            items.append(&mut st.items);
            (st.end.unwrap_or(End::Terminated), items)
        };
        self.cells.lock().unwrap_or_else(|e| e.into_inner()).remove(&cell.id);
        render(status(end, &cell.id).as_str(), items, max_tokens, started)
    }

    /// Wait for the cell to end or yield, or the yield time to pass (+1 s from 10 s on).
    fn observe(&self, cell: &Arc<Cell>, yield_ms: u64, max_tokens: usize, started: Instant, abort: &AtomicBool) -> Out {
        let grace = if yield_ms >= 10_000 { 1_000 } else { 0 };
        let deadline = started + Duration::from_millis(yield_ms.saturating_add(grace));
        let mut st = cell.lock();
        st.observing = true;
        loop {
            if st.yielded.is_some() || st.end.is_some() {
                break;
            }
            if abort.load(Ordering::Relaxed) {
                drop(st);
                self.terminate_all();
                return Out::text("aborted by user".into(), true);
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            st = cell.cv.wait_timeout(st, (deadline - now).min(POLL)).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.observing = false;
        let (end, items) = match st.yielded.take() {
            Some(y) => (None, y),
            None => (st.end, std::mem::take(&mut st.items)),
        };
        drop(st);
        if end.is_some() {
            self.cells.lock().unwrap_or_else(|e| e.into_inner()).remove(&cell.id);
        }
        render(&end.map(|e| status(e, &cell.id)).unwrap_or_else(|| format!("Script running with cell ID {}", cell.id)), items, max_tokens, started)
    }
}

fn status(e: End, _id: &str) -> String {
    match e {
        End::Completed => "Script completed",
        End::Failed => "Script failed",
        End::Terminated => "Script terminated",
    }
    .into()
}

/// `ExecWaitArgs { cell_id: String, yield_time_ms: u64 = 10000, max_tokens: Option<usize>, terminate: bool }`.
fn parse_wait(raw: &str) -> Result<(String, u64, Option<usize>, bool), String> {
    let args = parse_args(raw)?;
    let Json::Obj(m) = &args else { return Err(format!("failed to parse function arguments: {}", exec::invalid_type(&args, "struct ExecWaitArgs"))) };
    let (mut id, mut y, mut t, mut term) = (None, DEFAULT_WAIT_YIELD_TIME_MS, None, false);
    for (k, v) in m {
        let r: Result<(), String> = match k.as_str() {
            "cell_id" => exec::as_string(v).map(|s| id = Some(s)),
            "yield_time_ms" => exec::as_u64(v).map(|n| y = n),
            "max_tokens" => exec::opt(v, exec::as_usize).map(|n| t = n),
            "terminate" => exec::as_bool(v).map(|b| term = b),
            _ => Ok(()),
        };
        r.map_err(|e| exec::perr_raw(e, raw, Some(k)))?;
    }
    let id = id.ok_or_else(|| exec::perr_raw("missing field `cell_id`".into(), raw, None))?;
    Ok((id, y, t, term))
}

/// Record the cell's end (unless it was terminated): the error item, the store commit, wake the
/// observer, cancel the nested calls still running.
fn finish(cm: &CodeMode, cell: &Cell, writes: &Mutex<Vec<(String, String)>>, end: End, err: Option<String>) {
    let mut st = cell.lock();
    if st.end.is_some() {
        return;
    }
    if let Some(e) = err {
        st.items.push(wire::input_text(&format!("Script error:\n{e}")));
    }
    let w = std::mem::take(&mut *writes.lock().unwrap_or_else(|e| e.into_inner()));
    cm.store.lock().unwrap_or_else(|e| e.into_inner()).extend(w);
    st.end = Some(end);
    cell.abort.store(true, Ordering::Relaxed);
    cell.cv.notify_all();
}

/// The cell thread: evaluate the module, then run jobs, settle tool calls and fire timers until
/// the module promise settles, `exit()` is called, the script fails or the cell is terminated.
fn run_cell(cm: Arc<CodeMode>, cell: Arc<Cell>, code: String) {
    let (tx, rx) = mpsc::channel::<(f64, String)>();
    let snapshot = cm.store.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let loc = Arc::new(Mutex::new(Local { exited: false, failed: None, timers: Vec::new(), next_timer: 1, next_tool: 1, store: snapshot, writes: Vec::new() }));
    let host = CellHost { cm: cm.clone(), cell: cell.clone(), loc: loc.clone(), tx };
    let done = |end: End, err: Option<String>| {
        let w = std::mem::take(&mut loc.lock().unwrap_or_else(|e| e.into_inner()).writes);
        finish(&cm, &cell, &Mutex::new(w), end, err);
    };
    let Some(mut js) = Js::new(Box::new(host), cell.interrupt.clone(), PRELUDE) else {
        return done(End::Failed, Some("failed to start the JavaScript runtime".into()));
    };
    js.eval_module("exec_main.mjs", &code);
    // the outcome once the script stopped or failed: Some((end, error))
    let outcome = |loc: &Mutex<Local>| -> Option<(End, Option<String>)> {
        let l = loc.lock().unwrap_or_else(|e| e.into_inner());
        if l.exited {
            Some((End::Completed, None))
        } else {
            l.failed.clone().map(|e| (End::Failed, Some(e)))
        }
    };
    loop {
        js.run_jobs();
        if cell.lock().end.is_some() {
            return; // terminated
        }
        if let Some((end, err)) = outcome(&loc) {
            return done(end, err);
        }
        match js.state() {
            State::Fulfilled => return done(End::Completed, None),
            State::Rejected => {
                let (end, err) = outcome(&loc).unwrap_or((End::Failed, Some(String::new())));
                return done(end, err);
            }
            State::Pending => {}
        }
        let next = loc.lock().unwrap_or_else(|e| e.into_inner()).timers.iter().map(|t| t.0).min();
        let wait = next.map(|d| d.saturating_duration_since(Instant::now())).unwrap_or(POLL).min(POLL);
        if let Ok((id, s)) = rx.recv_timeout(wait) {
            js.call("__settle", id, Some(&s));
            while let Ok((id, s)) = rx.try_recv() {
                js.run_jobs();
                js.call("__settle", id, Some(&s));
            }
            continue;
        }
        // due timers in (deadline, id) order, each followed by its microtasks
        loop {
            let due = {
                let mut l = loc.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let pick = l.timers.iter().enumerate().filter(|(_, t)| t.0 <= now).min_by_key(|(_, t)| (t.0, t.1)).map(|(i, _)| i);
                pick.map(|i| l.timers.remove(i).1)
            };
            let Some(id) = due else { break };
            js.call("__timer", id as f64, None);
            js.run_jobs();
            if outcome(&loc).is_some() || cell.lock().end.is_some() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cm() -> (Arc<CodeMode>, PathBuf) {
        let d = std::env::temp_dir().join(format!("mh-codex-cm-{}", mh_core::util::rand64()));
        std::fs::create_dir_all(&d).unwrap();
        (CodeMode::new(Arc::new(Exec::new()), &d, mh_mcp::Servers::none()), d)
    }

    fn run(c: &Arc<CodeMode>, src: &str) -> String {
        let a = AtomicBool::new(false);
        c.exec("call_x", src, &a).output.to_string()
    }

    fn wall(s: String) -> String {
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find("Wall time ") {
            out.push_str(&rest[..i + 10]);
            rest = &rest[i + 10..];
            let j = rest.find(' ').unwrap();
            out.push('W');
            rest = &rest[j..];
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn helpers_and_errors() {
        let (c, d) = cm();
        assert_eq!(wall(run(&c, r#"text(undefined); text(null); text(true); text(3.5); text([1,"a",{b:2}]); text({x:1,y:[null]}); text("s");"#)), r#"[{"type":"input_text","text":"Script completed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"undefined"},{"type":"input_text","text":"null"},{"type":"input_text","text":"true"},{"type":"input_text","text":"3.5"},{"type":"input_text","text":"[1,\"a\",{\"b\":2}]"},{"type":"input_text","text":"{\"x\":1,\"y\":[null]}"},{"type":"input_text","text":"s"}]"#);
        assert_eq!(wall(run(&c, r#"text("before"); throw "plain string";"#)), r#"[{"type":"input_text","text":"Script failed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"before"},{"type":"input_text","text":"Script error:\nplain string"}]"#);
        assert_eq!(wall(run(&c, r#"text("a"); exit(); text("b");"#)), r#"[{"type":"input_text","text":"Script completed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"a"}]"#);
        assert_eq!(wall(run(&c, "import fs from \"fs\";")), r#"[{"type":"input_text","text":"Script failed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"Script error:\nUnsupported import in exec: fs"}]"#);
        assert_eq!(wall(run(&c, "try { await tools.exec_command({}); } catch (e) { text(typeof e); text(e); }")), r#"[{"type":"input_text","text":"Script completed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"string"},{"type":"input_text","text":"failed to parse function arguments: missing field `cmd` at line 1 column 2"}]"#);
        assert!(run(&c, "await tools.apply_patch({x:1});").contains("Script error:\\ntool `apply_patch` expects a string input"));
        assert!(run(&c, "await tools.exec_command(\"echo\");").contains("Script error:\\ntool `exec_command` expects a JSON object for arguments"));
        let r = run(&c, "function f(){ throw new TypeError(\"bad type\"); }\nf();");
        assert!(r.contains("Script error:\\nTypeError: bad type\\n    at f (exec_main.mjs:1:"), "{}", r);
        assert!(r.contains("\\n    at exec_main.mjs:2:"), "{}", r);
        let r = run(&c, "nope();");
        assert!(r.contains("Script error:\\nReferenceError: nope is not defined\\n    at exec_main.mjs:1:"), "{}", r);
        let r = run(&c, "try { exit(); } catch (e) { text('caught'); }\ntext('after');");
        assert!(!r.contains("caught") && !r.contains("after") && r.contains("Script completed"), "{}", r);
        assert!(run(&c, "let x = ;").contains("Script error:\\nSyntaxError: "));
        assert_eq!(wall(run(&c, "text(ALL_TOOLS.map(t=>t.name).join(\",\"));\ntext(Object.keys(tools).join(\",\")); text(typeof console);")), r#"[{"type":"input_text","text":"Script completed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"apply_patch,clock__curr_time,exec_command,list_mcp_resource_templates,list_mcp_resources,read_mcp_resource,view_image,write_stdin"},{"type":"input_text","text":"apply_patch,clock__curr_time,exec_command,list_mcp_resource_templates,list_mcp_resources,read_mcp_resource,view_image,write_stdin"},{"type":"input_text","text":"undefined"}]"#);
        assert!(run(&c, "text(ALL_TOOLS[1].description)").contains("Return the current time in UTC.\\n\\nTools for reading and waiting on time.\\n\\nexec tool declaration:"));
        assert!(run(&c, "const r = await tools.list_mcp_resources({}); text(r); text(typeof r);").contains(r#""{\"resources\":[]}"},{"type":"input_text","text":"string"}"#));
        assert!(run(&c, "try { await tools.read_mcp_resource({server:\"x\",uri:\"y\"}); } catch (e) { text(e); }").contains("unknown MCP server 'x' for the selected environment"));
        let t = run(&c, "const t = await tools.clock__curr_time({}); text(Object.keys(t).join(\",\")); text(t.current_time.length);");
        assert!(t.contains(r#""text":"current_time"},{"type":"input_text","text":"23"}"#), "{}", t);
        assert_eq!(run(&c, ""), "\"exec expects raw JavaScript source text (non-empty). Provide JS only, optionally with first-line `// @exec: {\\\"yield_time_ms\\\": 10000, \\\"max_output_tokens\\\": 1000}`.\"");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn exec_store_yield_wait() {
        let (c, d) = cm();
        std::fs::write(d.join("hello.txt"), "hello world\n").unwrap();
        let a = AtomicBool::new(false);
        let r = c.exec("call_1", "const r = await tools.exec_command({cmd: \"cat hello.txt\"});\ntext(r.output);\ntext(Object.keys(r).join(\",\"));\nstore(\"first\", r.exit_code);\n", &a).output.to_string();
        assert!(r.contains(r#""text":"hello world\n"},{"type":"input_text","text":"chunk_id,wall_time_seconds,exit_code,original_token_count,output"}"#), "{}", r);
        let r = c.exec("call_2", "// @exec: {\"yield_time_ms\": 10000}\nconst out = await tools.apply_patch(\"*** Begin Patch\\n*** Update File: hello.txt\\n@@\\n-hello world\\n+hello codex\\n*** End Patch\\n\");\ntext(out);\nnotify(\"patched\");\n", &a).output.to_string();
        assert!(r.ends_with(r#"{"type":"input_text","text":"{}"}]"#), "{}", r);
        assert!(c.take_notifies().is_empty(), "no turn running");
        assert_eq!(std::fs::read_to_string(d.join("hello.txt")).unwrap(), "hello codex\n");
        c.set_active(true);
        c.exec("call_n", "notify(\"n1\")", &a);
        let n = c.take_notifies();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].str("name"), Some("exec"));
        assert_eq!(n[0].str("output"), Some("n1"));
        let r = c.exec("call_3", "text(load(\"first\")); text(load(\"missing\"));", &a).output.to_string();
        assert!(r.contains(r#""text":"0"},{"type":"input_text","text":"undefined"}"#), "{}", r);
        let r = c.exec("call_4", "// @exec: {\"yield_time_ms\": 300}\ntext(\"start\");\nawait new Promise((r) => setTimeout(r, 800));\ntext(\"end\");\n", &a).output.to_string();
        assert_eq!(wall(r), r#"[{"type":"input_text","text":"Script running with cell ID 5\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"start"}]"#);
        let r = c.wait(r#"{"cell_id": "5", "yield_time_ms": 10000}"#, &a).output.to_string();
        assert!(r.starts_with(r#"[{"type":"input_text","text":"Script completed\nWall time "#), "{}", r);
        assert!(r.ends_with(r#"{"type":"input_text","text":"end"}]"#), "{}", r);
        // finished cells are gone
        assert_eq!(wall(c.wait(r#"{"cell_id": "5"}"#, &a).output.to_string()), r#"[{"type":"input_text","text":"Script failed\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"Script error:\nexec cell 5 not found"}]"#);
        // yield_control, then terminate
        assert_eq!(wall(c.exec("call_6", "yield_control(); text(\"x\"); while (true) {}", &a).output.to_string()), "\"Script running with cell ID 6\\nWall time W seconds\\nOutput:\\n\"");
        assert_eq!(wall(c.wait(r#"{"cell_id":"6","terminate":true}"#, &a).output.to_string()), r#"[{"type":"input_text","text":"Script terminated\nWall time W seconds\nOutput:\n"},{"type":"input_text","text":"x"}]"#);
        assert_eq!(c.wait(r#"{}"#, &a).text, "failed to parse function arguments: missing field `cell_id` at line 1 column 2");
        // parse errors take no cell id
        assert_eq!(c.exec("call_7", "// @exec: {\"nope\": 1}\ntext(1)", &a).text, "exec pragma only supports `yield_time_ms` and `max_output_tokens`; got `nope`");
        assert!(c.exec("call_8", "text(1)", &a).text.contains(""));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn truncation() {
        let items = vec![wire::input_text("0123456789012345678901234567890123456789")];
        let out = formatted_output(items, 5);
        assert_eq!(out[0].str("text").unwrap(), "Warning: truncated output (original token count: 10)\nTotal output lines: 1\n\n0123456789…5 tokens truncated…0123456789");
        let items = vec![wire::input_text("ab"), wire::input_text("cd")];
        assert_eq!(formatted_output(items.clone(), 5).len(), 2);
        let img = Json::obj().with("type", "input_image").with("image_url", "data:x").with("detail", "high");
        let out = formatted_output(vec![wire::input_text(""), wire::input_text("0123456789"), img, wire::input_text("zz")], 2);
        assert_eq!(Json::Arr(out).to_string(), r#"[{"type":"input_text","text":"0123…1 tokens truncated…6789"},{"type":"input_image","image_url":"data:x","detail":"high"},{"type":"input_text","text":"[omitted 1 text items ...]"}]"#);
        assert_eq!(parse_exec_source("// @exec: {\"yield_time_ms\": 1.5}\nx").unwrap_err(), "exec pragma fields `yield_time_ms` and `max_output_tokens` must be non-negative safe integers: invalid type: floating point `1.5`, expected u64");
        assert_eq!(parse_exec_source("  // @exec: {\"max_output_tokens\": 7}\nx\ny").unwrap(), ("x\ny".to_string(), None, Some(7)));
        assert_eq!(parse_exec_source("// @exec: {}").unwrap_err(), "exec pragma must be followed by JavaScript source on subsequent lines");
        // A raised pragma budget still meets the 12 000-token history cap: 20 items of 4000 bytes
        // (1000 tokens) under a 500 000-token render budget keep the header + 11 whole items, cut
        // the 12th and count the rest as omitted (as codex did with the real Cua Driver).
        let items = (0..20).map(|_| wire::input_text(&"x".repeat(4000))).collect();
        let Json::Arr(out) = render("Script completed", items, 500_000, Instant::now()).output else { panic!() };
        assert_eq!(out.len(), 14);
        assert!(out[12].str("text").unwrap().contains("tokens truncated"));
        assert_eq!(out[13].str("text"), Some("[omitted 8 text items ...]"));
    }
}
