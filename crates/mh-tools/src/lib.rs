//! Tool implementations shared by harnesses: files (read/write/edit), glob/grep, the shell with
//! background jobs, web_fetch/web_search, read_image, the working directory and todos.
//!
//! A harness owns the tool *list* (names, descriptions, schemas) and the dispatch; this crate owns
//! what a tool does. Model-facing output texts follow dsh 0.2.1's templates, the first harness that
//! uses them; a harness with other wording wraps or replaces a tool.

pub mod attach;
pub mod bash;
pub mod fs;
pub mod image;
pub mod img;
pub mod jobs;
pub mod search;
pub mod walk;
pub mod web;

pub use mh_core::json;
pub use mh_core::msg::ToolDef;
use mh_core::json::Json;
use mh_core::provider::Provider;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

static PATH_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set the PATH that shell and MCP stdio subprocesses get (a host that was started without the
/// user's login PATH, e.g. from a GUI, computes it and sets it once).
pub fn set_path(p: String) {
    let _ = PATH_OVERRIDE.set(p);
}

/// Give `cmd` the PATH set with [`set_path`], if any.
pub fn apply_path(cmd: &mut std::process::Command) {
    if let Some(p) = PATH_OVERRIDE.get() {
        cmd.env("PATH", p);
    }
}

/// Fingerprint of a file as last observed by read/write/edit (fs-observation-policy analogue).
#[derive(Clone, PartialEq)]
pub struct Seen {
    pub mtime: Option<SystemTime>,
    pub len: u64,
}

pub struct Ctx {
    /// The session workspace (fixed; `DSH_WORKSPACE`).
    pub workdir: PathBuf,
    /// The current working directory (dsh-working-directory): relative paths, bash, glob/grep, skills
    /// and new subagents use it; `working_directory` changes it.
    cwd: Mutex<PathBuf>,
    /// Forward proxy for web_fetch (plain HTTP, absolute-form requests).
    pub proxy: Option<String>,
    /// The provider whose server-side search `web_search` uses.
    pub search: Option<std::sync::Arc<dyn Provider>>,
    pub spill_dir: PathBuf,
    pub observed: Mutex<HashMap<PathBuf, Seen>>,
    pub todos: Mutex<Json>,
    pub jobs: Arc<jobs::Jobs>,
}

impl Ctx {
    pub fn new(workdir: PathBuf, proxy: Option<String>, session_id: &str) -> Ctx {
        let spill_dir = std::env::temp_dir().join("minimal-harness-spill").join(session_id);
        Ctx { cwd: Mutex::new(workdir.clone()), workdir, proxy, search: None, spill_dir, observed: Mutex::new(HashMap::new()), todos: Mutex::new(Json::Arr(vec![])), jobs: Default::default() }
    }
    /// dsh `WorkingDirectoryService.ensure`: the current directory; when it no longer exists, the
    /// session workspace again, with dsh's notice queued for the next request.
    pub fn cwd(&self) -> PathBuf {
        let mut c = self.cwd.lock().unwrap();
        if !c.is_dir() && *c != self.workdir && self.workdir.is_dir() {
            let notice = format!("The working directory {} is unavailable. The working directory is now {}.", quoted(&c), quoted(&self.workdir));
            *c = self.workdir.clone();
            self.jobs.push_quiet(vec![notice]);
        }
        c.clone()
    }
    /// Set the current directory without a notice (a restored or a new child session).
    pub fn set_cwd(&self, d: PathBuf) {
        *self.cwd.lock().unwrap() = d;
    }
    /// Resolve a model-supplied path against the current directory.
    pub fn resolve(&self, p: &str) -> PathBuf {
        let p = Path::new(p);
        let joined = if p.is_absolute() { p.to_path_buf() } else { self.cwd().join(p) };
        normalize(&joined)
    }
    /// Show `p` relative to the current directory when inside it (as dsh's search tools do).
    pub fn rel(&self, p: &Path) -> String {
        match p.strip_prefix(self.cwd()) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => p.to_string_lossy().to_string(),
        }
    }
    pub fn spill(&self, name: &str, text: &str) -> Option<String> {
        std::fs::create_dir_all(&self.spill_dir).ok()?;
        let id = format!("{:012x}", mh_core::util::rand64() & 0xffff_ffff_ffff);
        let p = self.spill_dir.join(format!("{}-{}", id, name));
        std::fs::write(&p, text).ok()?;
        Some(p.to_string_lossy().to_string())
    }
}

fn quoted(p: &Path) -> String {
    Json::Str(p.to_string_lossy().into_owned()).to_string() // JSON.stringify
}

/// The canonical absolute form of an existing path (dsh `processPath`), without Windows' `\\?\` prefix.
pub fn realpath(p: &Path) -> PathBuf {
    let r = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    #[cfg(windows)]
    {
        let s = r.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if rest.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(rest);
            }
        }
    }
    r
}

/// dsh-tool-working-directory over dsh-working-directory: print the current directory, or change
/// it (`cd`, relative to the current one) and queue dsh's notice for the next request. Running
/// processes keep their directories; each bash call starts a new process in the current one.
pub fn working_directory(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let Some(cd) = args.str("cd") else { return Ok(ctx.cwd().to_string_lossy().into_owned()) };
    if cd.is_empty() {
        return Err("working-directory: cd must not be empty".into());
    }
    let target = ctx.resolve(cd);
    if !target.is_dir() {
        return Err(format!("working-directory: directory does not exist: {}", Json::Str(cd.to_string()).to_string()));
    }
    let dir = realpath(&target);
    let previous = ctx.cwd();
    if previous != dir {
        ctx.set_cwd(dir.clone());
        ctx.jobs.push_quiet(vec![format!("The working directory changed from {} to {}.", quoted(&previous), quoted(&dir))]);
    }
    Ok(dir.to_string_lossy().into_owned())
}

pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c.as_os_str()),
        }
    }
    out
}

pub struct Output {
    pub text: String,
    pub is_error: bool,
    /// Model-facing content with images in place (see `Msg::Tool`); empty for text-only results.
    pub parts: Vec<mh_core::msg::Part>,
}

/// Validate `args` against the subset of JSON Schema used by our tool schemas.
fn validate(schema: &Json, v: &Json, path: &str, out: &mut Vec<String>) {
    let disp = |p: &str| if p.is_empty() { "arguments".to_string() } else { p.to_string() };
    let ty = schema.str("type").unwrap_or("");
    let ok = match ty {
        "object" => v.is_obj(),
        "array" => v.as_arr().is_some(),
        "string" => v.as_str().is_some(),
        "number" => v.as_f64().is_some(),
        "boolean" => v.as_bool().is_some(),
        _ => true,
    };
    if !ok {
        out.push(format!("\"{}\" must be {} {}", disp(path), if ty == "array" || ty == "object" { "an" } else { "a" }, ty));
        return;
    }
    if let Some(en) = schema.get("enum").and_then(|e| e.as_arr()) {
        if !en.contains(v) {
            out.push(format!("\"{}\" must be one of {}", disp(path), Json::Arr(en.clone()).to_string()));
        }
    }
    if let (Json::Obj(m), Some(props)) = (v, schema.get("properties")) {
        for r in schema.get("required").and_then(|r| r.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]) {
            let k = r.as_str().unwrap_or("");
            if v.get(k).is_none() {
                out.push(format!("missing required property \"{}\"", if path.is_empty() { k.to_string() } else { format!("{}.{}", path, k) }));
            }
        }
        for (k, val) in m {
            let p = if path.is_empty() { k.clone() } else { format!("{}.{}", path, k) };
            match props.get(k) {
                Some(s) => validate(s, val, &p, out),
                None => {
                    if schema.get("additionalProperties") == Some(&Json::Bool(false)) {
                        out.push(format!("\"{}\" is not a declared property (additionalProperties: false)", p));
                    }
                }
            }
        }
    }
    if let (Some(a), Some(items)) = (v.as_arr(), schema.get("items")) {
        for (i, x) in a.iter().enumerate() {
            validate(items, x, &format!("{}[{}]", path, i), out);
        }
    }
}

/// Parse and schema-check a call's arguments.
pub fn check_args(defs: &[ToolDef], name: &str, raw_args: &str) -> Result<Json, Output> {
    let def = match defs.iter().find(|d| d.name == name) {
        Some(d) => d,
        None => return Err(err(format!("unknown tool \"{}\"", name))),
    };
    let args = Json::parse(raw_args).unwrap_or(Json::Str(raw_args.to_string()));
    let mut v = Vec::new();
    validate(&def.schema, &args, "", &mut v);
    if !v.is_empty() {
        return Err(err(format!("invalid arguments: {}", v.join("; "))));
    }
    Ok(args)
}

/// Wrap a tool implementation's result as the model sees it.
pub fn output(r: Result<String, String>) -> Output {
    match r {
        Ok(text) => Output { text, is_error: false, parts: Vec::new() },
        Err(e) => err(e),
    }
}

pub fn err(m: String) -> Output {
    Output { text: format!("Error: {}", m), is_error: true, parts: Vec::new() }
}

fn est(len: usize) -> usize {
    (len + 3) / 4 + 4
}

/// dsh-spill-policy: results over 12500 estimated tokens keep a head and tail plus a notice
/// pointing at the full text saved to a file.
pub fn spill_policy(ctx: &Ctx, name: &str, text: String) -> String {
    const MAX: usize = 12500;
    let n = text.chars().count();
    if est(n) <= MAX {
        return text;
    }
    let total_bytes = text.len();
    let path = match ctx.spill(&format!("{}.txt", name), &text) {
        Some(p) => p,
        None => return text,
    };
    let notice = |omitted: usize| format!("(Omitted {} bytes. Full formatted result stored at: {}. Use read with offset/limit, or grep this path to search within it.)", omitted, path);
    let worst = notice(total_bytes);
    let reserved = est("\n\n[...]\n\n".len()) - 1 + est(worst.len() + 2);
    let b = MAX.saturating_sub(reserved);
    let head_chars = ((b + 1) / 2).saturating_sub(4) * 4;
    let tail_chars = (b / 2).saturating_sub(4) * 4;
    let chars: Vec<char> = text.chars().collect();
    let head: String = chars[..head_chars.min(n)].iter().collect();
    let tail: String = chars[n.saturating_sub(tail_chars)..].iter().collect();
    let omitted = total_bytes.saturating_sub(head.len() + tail.len());
    format!("{}\n\n[...]\n\n{}\n\n{}", head, tail, notice(omitted))
}

/// `todo_write`; `on_update` sees the new list (the host shows it).
pub fn todo_write(ctx: &Ctx, args: &Json, on_update: &mut dyn FnMut(&Json)) -> Result<String, String> {
    let mut list = Vec::new();
    let (mut p, mut ip, mut c) = (0, 0, 0);
    let mut seen = Vec::new();
    for t in args.get("todos").and_then(|t| t.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]) {
        let content = t.str("content").unwrap_or("").trim().to_string();
        if content.is_empty() {
            return Err("invalid todo: `content` must be a non-empty string".into());
        }
        if seen.contains(&content) {
            return Err(format!("invalid todos: duplicate content {}", Json::Str(content).to_string()));
        }
        let status = t.str("status").unwrap_or("pending");
        match status {
            "pending" => p += 1,
            "in_progress" => ip += 1,
            _ => c += 1,
        }
        seen.push(content.clone());
        list.push(Json::obj().with("content", content).with("status", status));
    }
    let j = Json::Arr(list);
    on_update(&j);
    *ctx.todos.lock().unwrap() = j;
    Ok(format!("Updated todo list: {} pending, {} in progress, {} completed.", p, ip, c))
}

