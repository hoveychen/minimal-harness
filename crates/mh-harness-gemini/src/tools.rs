//! gemini-cli's seven core tools with their model-facing texts: `list_directory`, `read_file`,
//! `grep_search` (the ripgrep variant), `glob`, `replace`, `write_file`, `run_shell_command`.
//!
//! What the model sees follows the scheduler, not the tool classes: a parameter or path problem
//! (`build`) and a `ToolResult.error` come back as `{"error": <message>}`, everything else as
//! `{"output": <llmContent>}` (many soft failures included). Then the scheduler's output caps:
//! shell output over `min(4 * remaining tokens, 40000)` characters is cut 20/80 into head and tail,
//! any output over 64 KiB is cut to 64 KiB; both save the full text under the project temp dir.
//!
//! TODO(mh-tools): the file walking, glob and process plumbing overlap with mh-tools (dsh texts);
//! merge the shared mechanics there once a second harness needs them, keep the texts here.

use crate::context::{self, Ignore};
use mh_core::json::Json;
use mh_core::msg::{Image, Part, ToolDef};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;

const TOOLS_JSON: &str = include_str!("upstream/tools.json");
/// `MAX_STORED_TOOL_OUTPUT_BYTES`
pub const MAX_OUTPUT_BYTES: usize = 65536;
/// `DEFAULT_MAX_LINES_TEXT_FILE` / `MAX_LINE_LENGTH_TEXT_FILE`
const MAX_LINES: usize = 2000;
const MAX_LINE_LEN: usize = 2000;
/// `truncateToolOutputThreshold` default.
pub const SHELL_THRESHOLD: usize = 40000;

pub struct Out {
    pub text: String,
    pub is_error: bool,
    pub parts: Vec<Part>,
}

impl Out {
    pub fn ok(s: impl Into<String>) -> Out {
        Out { text: s.into(), is_error: false, parts: vec![] }
    }
    pub fn err(s: impl Into<String>) -> Out {
        Out { text: s.into(), is_error: true, parts: vec![] }
    }
}

/// Per-session tool state.
pub struct Ctx {
    pub workdir: PathBuf,
    pub gemini_home: PathBuf,
    pub temp_dir: PathBuf,
    pub session: String,
    /// GEMINI.md files already in the context (session context or an earlier JIT injection).
    pub loaded_md: RefCell<HashSet<PathBuf>>,
    /// The shell truncation threshold for the next call (the agent updates it per step).
    pub shell_threshold: Cell<usize>,
    pub ig: Ignore,
    /// The session's MCP servers (feature `mcp`).
    #[cfg(feature = "mcp")]
    pub mcp: std::sync::Arc<mh_mcp::Servers>,
}

impl Ctx {
    pub fn new(workdir: &Path, gemini_home: &Path, session: &str) -> Ctx {
        let loaded = context::project_memory_paths(workdir, gemini_home).into_iter().collect();
        Ctx {
            workdir: workdir.to_path_buf(),
            gemini_home: gemini_home.to_path_buf(),
            temp_dir: context::project_temp_dir(workdir, gemini_home),
            session: session.into(),
            loaded_md: RefCell::new(loaded),
            shell_threshold: Cell::new(SHELL_THRESHOLD),
            ig: Ignore::new(workdir),
            #[cfg(feature = "mcp")]
            mcp: mh_mcp::Servers::none(),
        }
    }
}

pub fn declarations() -> Vec<ToolDef> {
    let j = Json::parse(TOOLS_JSON).expect("upstream/tools.json");
    j.as_arr()
        .unwrap()
        .iter()
        .map(|t| ToolDef { name: t.str("name").unwrap().into(), description: t.str("description").unwrap().into(), schema: t.get("parametersJsonSchema").cloned().unwrap() })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Dispatch

/// Runs one function call. `call_id` names the saved full output when a cap applies.
pub fn run(ctx: &Ctx, defs: &[ToolDef], name: &str, raw_args: &str, call_id: &str, abort: &AtomicBool) -> Out {
    let def = match defs.iter().find(|d| d.name == name) {
        Some(d) => d,
        None => return Out::err(not_found(name, defs)),
    };
    let args = if raw_args.trim().is_empty() { Json::obj() } else { Json::parse(raw_args).unwrap_or(Json::Null) };
    if let Err(e) = validate(&def.schema, &args) {
        return Out::err(e);
    }
    let mut out = match name {
        "read_file" => read_file(ctx, &args),
        "list_directory" => list_directory(ctx, &args),
        "glob" => glob(ctx, &args),
        "grep_search" => crate::grep::grep_search(ctx, &args, abort),
        "replace" => crate::edit::replace(ctx, &args),
        "write_file" => write_file(ctx, &args),
        "run_shell_command" => crate::shell::run_shell_command(ctx, &args, call_id, abort),
        #[cfg(feature = "mcp")]
        _ if crate::mcp::route(&ctx.mcp, name).is_some() => {
            let (m, raw) = crate::mcp::route(&ctx.mcp, name).unwrap();
            crate::mcp::call(m, raw, &args, abort)
        }
        _ => Out::err(not_found(name, defs)),
    };
    if !out.is_error && out.text.len() > MAX_OUTPUT_BYTES {
        out.text = cap_bytes(ctx, name, call_id, &out.text);
    }
    out
}

/// `Tool "x" not found. Did you mean ...` (tool-utils.ts: three closest names by Levenshtein).
fn not_found(name: &str, defs: &[ToolDef]) -> String {
    let mut c: Vec<(usize, usize, &str)> = defs.iter().enumerate().map(|(i, d)| (levenshtein(name, &d.name), i, d.name.as_str())).collect();
    c.sort();
    let top: Vec<String> = c.iter().take(3).map(|x| format!("\"{}\"", x.2)).collect();
    let hint = if top.len() == 1 { format!(" Did you mean {}?", top[0]) } else if top.is_empty() { String::new() } else { format!(" Did you mean one of: {}?", top.join(", ")) };
    format!("Tool \"{}\" not found.{}", name, hint)
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The subset of ajv (`errorsText(..., {dataVar: 'params'})`, first error) our schemas need.
fn validate(schema: &Json, args: &Json) -> Result<(), String> {
    if !args.is_obj() {
        return Err("Value of params must be an object".into());
    }
    if let Some(req) = schema.get("required").and_then(|r| r.as_arr()) {
        for r in req {
            let k = r.as_str().unwrap_or("");
            if args.get(k).is_none() {
                return Err(format!("params must have required property '{}'", k));
            }
        }
    }
    if let Some(Json::Obj(props)) = schema.get("properties") {
        for (k, p) in props {
            let Some(v) = args.get(k) else { continue };
            let ty = p.str("type").unwrap_or("");
            let ok = match ty {
                "string" => matches!(v, Json::Str(_)),
                "integer" => matches!(v, Json::Num(n) if n.fract() == 0.0),
                "number" => matches!(v, Json::Num(_)),
                "boolean" => matches!(v, Json::Bool(_)),
                "array" => matches!(v, Json::Arr(_)),
                "object" => v.is_obj(),
                _ => true,
            };
            if !ok {
                return Err(format!("params/{} must be {}", k, ty));
            }
            if let (Some(min), Json::Num(n)) = (p.num("minimum"), v) {
                if *n < min {
                    return Err(format!("params/{} must be >= {}", k, min));
                }
            }
            if let (Json::Arr(items), Some(it)) = (v, p.get("items").and_then(|i| i.str("type"))) {
                for (i, x) in items.iter().enumerate() {
                    if it == "string" && !matches!(x, Json::Str(_)) {
                        return Err(format!("params/{}/{} must be string", k, i));
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn s<'a>(a: &'a Json, k: &str) -> Option<&'a str> {
    a.str(k)
}
pub fn b(a: &Json, k: &str) -> Option<bool> {
    a.get(k).and_then(|v| v.as_bool())
}
pub fn n(a: &Json, k: &str) -> Option<u64> {
    a.num(k).map(|x| x as u64)
}

// ---------------------------------------------------------------------------------------------
// Paths

/// `path.resolve(base, p)` (lexical).
pub fn resolve(base: &Path, p: &str) -> PathBuf {
    let joined = if Path::new(p).is_absolute() { PathBuf::from(p) } else { base.join(p) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// `resolveToRealPath`: symlinks resolved for the longest existing prefix.
pub fn realpath(p: &Path) -> PathBuf {
    if let Ok(r) = std::fs::canonicalize(p) {
        return r;
    }
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    while let Some(parent) = cur.parent().map(|x| x.to_path_buf()) {
        if let Some(n) = cur.file_name() {
            rest.push(n.to_os_string());
        }
        if let Ok(r) = std::fs::canonicalize(&parent) {
            let mut r = r;
            for n in rest.iter().rev() {
                r.push(n);
            }
            return r;
        }
        cur = parent;
    }
    p.to_path_buf()
}

/// `resolveDefensiveToolPath` + resolve + realpath (read_file / write_file / replace).
pub fn tool_path(ctx: &Ctx, p: &str) -> PathBuf {
    let p = p.replace('\0', "");
    let literal = resolve(&ctx.workdir, &p);
    if literal.exists() {
        return realpath(&literal);
    }
    if let Some(rest) = p.strip_prefix('@') {
        let first = rest.split('/').next().unwrap_or("");
        if !ctx.workdir.join(format!("@{}", first)).exists() {
            let rest = rest.strip_prefix('/').unwrap_or(rest);
            return realpath(&resolve(&ctx.workdir, rest));
        }
    }
    realpath(&literal)
}

/// `config.validatePathAccess`: `display` is the path the tool reports.
pub fn check_access(ctx: &Ctx, display: &Path) -> Result<(), String> {
    let ds = display.to_string_lossy();
    if ds.is_empty() {
        return Err("Invalid path: Path must be a non-empty string.".into());
    }
    if ds.chars().any(|c| c.is_control()) {
        return Err("Invalid path: Path contains invalid characters (newlines or control characters).".into());
    }
    if (ds.contains('"') || ds.contains("...")) && ds.len() > 20 {
        return Err("Invalid path: Path contains suspicious characters (double quotes or ellipses) and is too long to be a simple filename.".into());
    }
    if ds.len() > 4096 {
        return Err("Invalid path: Path is too long (maximum 4096 characters).".into());
    }
    let real = realpath(display);
    let ws = realpath(&ctx.workdir);
    let tmp = realpath(&ctx.temp_dir);
    if real.starts_with(&ws) || real.starts_with(&tmp) || real == realpath(&ctx.gemini_home.join("GEMINI.md")) {
        return Ok(());
    }
    Err(format!(
        "Path not in workspace: Attempted path \"{}\" resolves outside the allowed workspace directories: {} or the project temp directory: {}",
        ds,
        ctx.workdir.display(),
        ctx.temp_dir.display()
    ))
}

pub fn rel_slash(base: &Path, p: &Path) -> String {
    p.strip_prefix(base).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| p.to_string_lossy().into())
}

// ---------------------------------------------------------------------------------------------
// Output caps

/// The 64 KiB cap (tool-executor.ts + `truncateToolOutput`): saves the full text, keeps the head.
fn cap_bytes(ctx: &Ctx, name: &str, call_id: &str, text: &str) -> String {
    let file = save_output(ctx, name, call_id, text);
    let suffix = format!("\n... [Tool output truncated to conserve memory. For full output see: {}]", file);
    let budget = MAX_OUTPUT_BYTES.saturating_sub(suffix.len());
    let mut end = budget.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], suffix)
}

/// `<temp>/tool-outputs/session-<id>/<tool>__<call id>.txt`
pub fn save_output(ctx: &Ctx, name: &str, call_id: &str, text: &str) -> String {
    let dir = ctx.temp_dir.join("tool-outputs").join(format!("session-{}", ctx.session));
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join(format!("{}__{}.txt", name, call_id));
    let _ = std::fs::write(&f, text);
    f.display().to_string()
}

/// `toLocaleString('en-US')` for an integer.
pub fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// JIT project context (jit-context.ts)

/// GEMINI.md files between `p` and the workspace root not yet in the context, as the block
/// appended to a successful read/list/edit/write.
pub fn jit_context(ctx: &Ctx, p: &Path) -> String {
    let ws = &ctx.workdir;
    if !p.starts_with(ws) {
        return String::new();
    }
    let mut dirs = Vec::new();
    let mut d = if p.is_dir() { Some(p.to_path_buf()) } else { p.parent().map(|x| x.to_path_buf()) };
    while let Some(x) = d {
        if !x.starts_with(ws) {
            break;
        }
        dirs.push(x.clone());
        if &x == ws {
            break;
        }
        d = x.parent().map(|y| y.to_path_buf());
    }
    dirs.reverse();
    let mut files = Vec::new();
    let mut loaded = ctx.loaded_md.borrow_mut();
    for dir in dirs {
        let f = dir.join("GEMINI.md");
        if f.is_file() && !loaded.contains(&f) {
            if let Some(c) = context::read_memory_file(&f) {
                loaded.insert(f.clone());
                files.push((f, c));
            }
        }
    }
    let body = context::concatenate(&files);
    if body.is_empty() {
        return String::new();
    }
    format!("\n\n--- Newly Discovered Project Context ---\n{}\n--- End Project Context ---", body)
}

// ---------------------------------------------------------------------------------------------
// read_file

fn mime_for(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "aiff" | "aif" => "audio/aiff",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mpeg" | "mpg" => "video/mpeg",
        _ => return None,
    })
}

const BINARY_EXT: &[&str] = &[
    "zip", "tar", "gz", "exe", "dll", "so", "class", "jar", "war", "7z", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "bin", "dat", "obj", "o", "a", "lib", "wasm", "pyc", "pyo", "dylib", "bz2", "rar", "pak", "rpa",
];

/// `isBinaryFile`: a NUL byte, or > 30% non-printable bytes, in the first 4 KiB.
pub fn looks_binary(b: &[u8]) -> bool {
    let head = &b[..b.len().min(4096)];
    if head.is_empty() {
        return false;
    }
    if head.contains(&0) {
        return true;
    }
    let bad = head.iter().filter(|&&c| c < 9 || (c > 13 && c < 32)).count();
    bad as f64 / head.len() as f64 > 0.3
}

/// BOM-aware decoding (UTF-8/16), BOM dropped.
pub fn decode(b: &[u8]) -> String {
    if let Some(r) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(r).into();
    }
    let u16s = |r: &[u8], le: bool| -> String {
        let v: Vec<u16> = r.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&v)
    };
    if let Some(r) = b.strip_prefix(&[0xFF, 0xFE]) {
        return u16s(r, true);
    }
    if let Some(r) = b.strip_prefix(&[0xFE, 0xFF]) {
        return u16s(r, false);
    }
    String::from_utf8_lossy(b).into()
}

/// `split(/\r?\n/)`
pub fn split_lines(s: &str) -> Vec<&str> {
    s.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

fn read_file(ctx: &Ctx, a: &Json) -> Out {
    let fp = s(a, "file_path").unwrap_or("");
    if fp.trim().is_empty() {
        return Out::err("The 'file_path' parameter must be non-empty.");
    }
    let abs = tool_path(ctx, fp);
    if let Err(e) = check_access(ctx, &abs) {
        return Out::err(e);
    }
    let (start, end) = (n(a, "start_line"), n(a, "end_line"));
    if let (Some(s0), Some(e0)) = (start, end) {
        if s0 > e0 {
            return Out::err("start_line cannot be greater than end_line");
        }
    }
    if ctx.ig.ignored(&abs, false, true, true) {
        return Out::err(format!("File path '{}' is ignored by configured ignore patterns.", abs.display()));
    }
    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(_) => return Out::err(format!("File not found: {}", abs.display())),
    };
    if meta.is_dir() {
        return Out::err(format!("Path is a directory, not a file: {}", abs.display()));
    }
    if meta.len() > 20 * 1024 * 1024 {
        return Out::err(format!("File size exceeds the 20MB limit: {} ({:.2}MB)", abs.display(), meta.len() as f64 / (1024.0 * 1024.0)));
    }
    let bytes = match std::fs::read(&abs) {
        Ok(b) => b,
        Err(e) => return Out::err(format!("Error reading file {}: {}", abs.display(), e)),
    };
    let ext = abs.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let rel = rel_slash(&ctx.workdir, &abs);
    let is_ts = matches!(ext.as_str(), "ts" | "mts" | "cts");
    if ext == "svg" {
        if bytes.len() > 1024 * 1024 {
            return Out::ok(format!("Cannot display content of SVG file larger than 1MB: {}", rel));
        }
    } else if let Some(mime) = mime_for(&ext).filter(|_| !is_ts) {
        let im = Image { media_type: mime.into(), data: mh_tools::img::b64_encode(&bytes) };
        return Out { text: "Binary content provided (1 item(s)).".into(), is_error: false, parts: vec![Part::Image(im)] };
    } else if !is_ts && (BINARY_EXT.contains(&ext.as_str()) || looks_binary(&bytes)) {
        return Out::ok(format!("Cannot display content of binary file: {}", rel));
    }
    let text = decode(&bytes);
    let lines = split_lines(&text);
    let total = lines.len();
    let (from, to) = match (start, end) {
        (None, None) => (0, total.min(MAX_LINES)),
        (Some(s0), None) => {
            let f = (s0 as usize - 1).min(total);
            (f, (f + MAX_LINES).min(total))
        }
        (None, Some(e0)) => (0, (e0 as usize).min(total)),
        (Some(s0), Some(e0)) => ((s0 as usize - 1).min(total), (e0 as usize).min(total)),
    };
    let mut cut = false;
    let sel: Vec<String> = lines[from.min(to)..to]
        .iter()
        .map(|l| {
            if l.chars().count() > MAX_LINE_LEN {
                cut = true;
                format!("{}... [truncated]", l.chars().take(MAX_LINE_LEN).collect::<String>())
            } else {
                l.to_string()
            }
        })
        .collect();
    let content = sel.join("\n");
    let mut out = if from > 0 || to < total || cut {
        format!(
            "\nIMPORTANT: The file content has been truncated.\nStatus: Showing lines {}-{} of {} total lines.\nAction: To read more of the file, you can use the 'start_line' and 'end_line' parameters in a subsequent 'read_file' call. For example, to read the next section of the file, use start_line: {}.\n\n--- FILE CONTENT (truncated) ---\n{}",
            from + 1,
            to,
            total,
            to + 1,
            content
        )
    } else {
        content
    };
    out.push_str(&jit_context(ctx, &abs));
    Out::ok(out)
}

// ---------------------------------------------------------------------------------------------
// list_directory

/// ls.ts `shouldIgnore`: `*` and `?` over the basename.
fn simple_glob(g: &str) -> Option<regex_lite::Regex> {
    let mut re = String::from("^");
    for c in g.chars() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            c => re.push_str(&regex_lite::escape(&c.to_string())),
        }
    }
    re.push('$');
    regex_lite::Regex::new(&re).ok()
}

fn list_directory(ctx: &Ctx, a: &Json) -> Out {
    let dp = s(a, "dir_path").unwrap_or("");
    let abs = resolve(&ctx.workdir, dp);
    if let Err(e) = check_access(ctx, &abs) {
        return Out::err(e);
    }
    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(_) => return Out::err(format!("Error listing directory: ENOENT: no such file or directory, stat '{}'", abs.display())),
    };
    if !meta.is_dir() {
        return Out::err(format!("Error: Path is not a directory: {}", abs.display()));
    }
    let ents: Vec<std::fs::DirEntry> = match std::fs::read_dir(&abs) {
        Ok(r) => r.flatten().collect(),
        Err(e) => return Out::err(format!("Error listing directory: {}", e)),
    };
    if ents.is_empty() {
        return Out::ok(format!("Directory {} is empty.", abs.display()));
    }
    let ignore: Vec<regex_lite::Regex> = a.get("ignore").and_then(|v| v.as_arr()).map(|v| v.iter().filter_map(|g| g.as_str().and_then(simple_glob)).collect()).unwrap_or_default();
    let ffo = a.get("file_filtering_options");
    let git = ffo.and_then(|o| b(o, "respect_git_ignore")).unwrap_or(true);
    let gem = ffo.and_then(|o| b(o, "respect_gemini_ignore")).unwrap_or(true);
    let mut items: Vec<(String, bool, u64)> = Vec::new();
    let mut ignored = 0;
    for e in ents {
        let name = e.file_name().to_string_lossy().to_string();
        let p = abs.join(&name);
        // filterFilesWithReport (counted) runs before the `ignore` globs (silent).
        if name == ".git" {
            if git {
                ignored += 1;
            }
            continue;
        }
        if ctx.ig.ignored(&p, false, git, gem) {
            ignored += 1;
            continue;
        }
        if ignore.iter().any(|r| r.is_match(&name)) {
            continue;
        }
        let m = std::fs::metadata(&p).ok();
        let is_dir = m.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        items.push((name, is_dir, if is_dir { 0 } else { m.map(|m| m.len()).unwrap_or(0) }));
    }
    items.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| context::locale_cmp(&x.0, &y.0)));
    let lines: Vec<String> = items.iter().map(|(n, d, sz)| if *d { format!("[DIR] {}", n) } else { format!("{} ({} bytes)", n, sz) }).collect();
    let mut out = format!("Directory listing for {}:\n{}", abs.display(), lines.join("\n"));
    if ignored > 0 {
        out.push_str(&format!("\n\n({} ignored)", ignored));
    }
    out.push_str(&jit_context(ctx, &abs));
    Out::ok(out)
}

// ---------------------------------------------------------------------------------------------
// glob

const COMMON_IGNORE_DIRS: [&str; 5] = ["node_modules", ".git", "bower_components", ".svn", ".hg"];

/// Regular files under `root`, symlinked directories not followed, the common VCS/dependency
/// directories skipped. `rel` is '/'-separated and relative to `root`.
pub fn walk_files(root: &Path, skip: &dyn Fn(&str, &Path) -> bool, f: &mut dyn FnMut(&Path, &str, &std::fs::Metadata) -> bool) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        for e in ents {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                if !COMMON_IGNORE_DIRS.contains(&name.as_str()) && !skip(&name, &p) {
                    stack.push(p);
                }
            } else if let Ok(m) = std::fs::metadata(&p) {
                if m.is_file() {
                    let rel = rel_slash(root, &p);
                    if !f(&p, &rel, &m) {
                        return;
                    }
                }
            }
        }
    }
}

fn glob(ctx: &Ctx, a: &Json) -> Out {
    let pattern = s(a, "pattern").unwrap_or("");
    let dir = realpath(&resolve(&ctx.workdir, s(a, "dir_path").filter(|d| !d.is_empty()).unwrap_or(".")));
    if let Err(e) = check_access(ctx, &dir) {
        return Out::err(e);
    }
    if !dir.exists() {
        return Out::err(format!("Search path does not exist {}", dir.display()));
    }
    if !dir.is_dir() {
        return Out::err(format!("Search path is not a directory: {}", dir.display()));
    }
    if pattern.trim().is_empty() {
        return Out::err("The 'pattern' parameter cannot be empty.");
    }
    let nocase = !b(a, "case_sensitive").unwrap_or(false);
    let git = b(a, "respect_git_ignore").unwrap_or(true);
    let gem = b(a, "respect_gemini_ignore").unwrap_or(true);
    let literal = dir.join(pattern).exists();
    let re = if literal {
        regex_lite::Regex::new(&format!("^{}{}$", if nocase { "(?i)" } else { "" }, regex_lite::escape(pattern.trim_start_matches("./"))))
    } else {
        match mh_tools::walk::glob_regex(pattern.trim_start_matches("./")) {
            Ok(r) => regex_lite::Regex::new(&format!("{}{}", if nocase { "(?i)" } else { "" }, r.as_str())),
            Err(e) => return Out::err(format!("Error during glob search operation: {}", e)),
        }
    };
    let re = match re {
        Ok(r) => r,
        Err(e) => return Out::err(format!("Error during glob search operation: {}", e)),
    };
    let mut found: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    let mut ignored = 0;
    let mut seen = HashSet::new();
    walk_files(&dir, &|_, _| false, &mut |p, rel, m| {
        if re.is_match(rel) {
            if ctx.ig.ignored(p, false, git, gem) {
                ignored += 1;
            } else {
                let rp = realpath(p);
                if seen.insert(rp.clone()) {
                    found.push((rp, m.modified().unwrap_or(std::time::UNIX_EPOCH)));
                }
            }
        }
        true
    });
    let where_ = format!("within {}", dir.display());
    if found.is_empty() {
        let ign = if ignored > 0 { format!(" ({} files were ignored)", ignored) } else { String::new() };
        return Out::ok(format!("No files found matching pattern \"{}\" {}{}", pattern, where_, ign));
    }
    let now = std::time::SystemTime::now();
    let recent = |t: &std::time::SystemTime| now.duration_since(*t).map(|d| d.as_secs() < 24 * 3600).unwrap_or(true);
    found.sort_by(|x, y| match (recent(&x.1), recent(&y.1)) {
        (true, true) => y.1.cmp(&x.1),
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => context::locale_cmp(&x.0.to_string_lossy(), &y.0.to_string_lossy()),
    });
    let ign = if ignored > 0 { format!(" ({} additional files were ignored)", ignored) } else { String::new() };
    let list: Vec<String> = found.iter().map(|f| f.0.display().to_string()).collect();
    Out::ok(format!("Found {} file(s) matching \"{}\" {}{}, sorted by modification time (newest first):\n{}", found.len(), pattern, where_, ign, list.join("\n")))
}

// ---------------------------------------------------------------------------------------------
// write_file

fn write_file(ctx: &Ctx, a: &Json) -> Out {
    let fp = s(a, "file_path").unwrap_or("");
    let content = s(a, "content").unwrap_or("");
    if fp.trim().is_empty() {
        return Out::err("Missing or empty \"file_path\"");
    }
    let abs = tool_path(ctx, fp);
    if let Err(e) = check_access(ctx, &abs) {
        return Out::err(e);
    }
    if abs.is_dir() {
        return Out::err(format!("Path is a directory, not a file: {}", abs.display()));
    }
    if crate::edit::has_omission(content) {
        return Out::err("`content` contains an omission placeholder (for example 'rest of methods ...'). Provide complete file content.");
    }
    let original = match std::fs::read(&abs) {
        Ok(b) => Some(decode(&b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Out::err(format!("Error checking existing file '{}': {}", abs.display(), e)),
    };
    let crlf = original.as_deref().map(|o| o.contains("\r\n")).unwrap_or(false);
    if let Some(p) = abs.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let on_disk = if crlf { content.replace("\r\n", "\n").replace('\n', "\r\n") } else { content.to_string() };
    if let Err(e) = std::fs::write(&abs, on_disk) {
        return Out::err(write_error(&abs, &e));
    }
    let mut out = match &original {
        None => format!("Successfully created and wrote to new file: {}. Here is the updated code:\n{}", abs.display(), content),
        Some(o) => format!("Successfully overwrote file: {}. Here is the updated code:\n{}", abs.display(), crate::edit::diff_snippet(o, content)),
    };
    out.push_str(&jit_context(ctx, &abs));
    Out::ok(out)
}

pub fn write_error(abs: &Path, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => format!("Permission denied writing to file: {} (EACCES)", abs.display()),
        _ if e.raw_os_error() == Some(28) => format!("No space left on device: {} (ENOSPC)", abs.display()),
        _ if e.raw_os_error() == Some(21) => format!("Target is a directory, not a file: {} (EISDIR)", abs.display()),
        _ => format!("Error writing to file '{}': {}", abs.display(), e),
    }
}
