//! Tool dispatch and the file tools. Model-facing texts are agy's where the capture or the binary
//! shows them (see UPSTREAM.md); a tool returns its body, and the agent adds agy's
//! `Created At` / `Completed At` stamp (success) or `Encountered error in tool execution: `
//! (failure).

use crate::sub::Hub;
use crate::{task, Cfg, Inbox};
use mh_core::json::Json;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// read_file limits (agy binary: 800 lines, 46080 bytes).
pub const READ_MAX_LINES: usize = 800;
pub const READ_MAX_BYTES: usize = 46080;

/// What a tool call runs with.
pub struct Env<'a> {
    pub cfg: &'a Arc<Cfg>,
    pub hub: &'a Arc<Hub>,
    /// The calling agent's conversation id.
    pub agent: &'a str,
    pub inbox: &'a Arc<Inbox>,
    pub cwd: &'a Path,
    pub abort: &'a AtomicBool,
}

pub fn s<'a>(a: &'a Json, k: &str) -> Option<&'a str> {
    a.str(k)
}

pub fn req<'a>(a: &'a Json, k: &str) -> Result<&'a str, String> {
    match a.str(k) {
        Some(v) => Ok(v),
        None => Err(format!("{} is required", k)),
    }
}

pub fn flag(a: &Json, k: &str) -> bool {
    a.get(k).and_then(|b| b.as_bool()).unwrap_or(false)
}

pub fn int(a: &Json, k: &str) -> Option<i64> {
    a.num(k).map(|n| n as i64)
}

fn path(env: &Env, a: &Json) -> Result<PathBuf, String> {
    let p = req(a, "Path")?;
    if p.is_empty() {
        return Err("Path is required".into());
    }
    let p = Path::new(p);
    Ok(if p.is_absolute() { p.to_path_buf() } else { env.cwd.join(p) })
}

pub fn run(env: &Env, name: &str, a: &Json) -> Result<String, String> {
    match name {
        "read_file" => read_file(env, a),
        "write_file" => write_file(env, a),
        "edit_file" => edit_file(env, a),
        "run_command" => task::run_command(env, a),
        "manage_task" => task::manage_task(env, a),
        "send_message" => crate::sub::send_message(env, a),
        "invoke_subagent" => crate::sub::invoke(env, a),
        "define_subagent" => crate::sub::define(env, a),
        "manage_subagents" => crate::sub::manage(env, a),
        "ask_question" => env.hub.ask(env.agent, a.get("questions").cloned().unwrap_or(Json::Null), env.abort),
        "call_mcp_tool" => call_mcp_tool(env, a),
        "list_resources" => {
            let server = req(a, "ServerName")?;
            env.cfg.mcp.resource("list_mcp_resources", &Json::obj().with("server", server), env.abort)
        }
        "read_resource" => {
            let server = req(a, "ServerName")?;
            env.cfg.mcp.resource("read_mcp_resource", &Json::obj().with("server", server).with("uri", s(a, "Uri").unwrap_or("")), env.abort)
        }
        _ => Err(format!("unknown tool {}", name)),
    }
}

fn read_text(p: &Path) -> Result<String, String> {
    if p.is_dir() {
        return Err(format!("{} is a directory", p.display()));
    }
    match std::fs::read(p) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err("file does not exist".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn read_file(env: &Env, a: &Json) -> Result<String, String> {
    let p = path(env, a)?;
    let text = read_text(&p)?;
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') || text.is_empty() {
        lines.pop();
    }
    let total = lines.len();
    let start = int(a, "StartLine").unwrap_or(1).max(1) as usize;
    if total == 0 {
        return Ok("Showing lines 0-0 of 0\n".into());
    }
    if start > total {
        return Err(format!("StartLine {} is beyond the end of the file ({} lines)", start, total));
    }
    let mut end = int(a, "EndLine").map(|e| e.max(start as i64) as usize).unwrap_or(total).min(total);
    end = end.min(start + READ_MAX_LINES - 1);
    let body: Vec<String> = (start..=end).map(|n| format!("{}: {}", n, lines[n - 1].trim_end_matches('\r'))).collect();
    let body = body.join("\n");
    let off = int(a, "ByteOffset").unwrap_or(0);
    if off < 0 {
        return Err(format!("invalid ByteOffset {}: must be non-negative", off));
    }
    let off = off as usize;
    if off > 0 && off >= body.len() {
        return Err(format!("invalid ByteOffset: offset {} is beyond the content length ({} bytes) of lines {}-{}", off, body.len(), start, end));
    }
    let off = floor_char(&body, off);
    let stop = floor_char(&body, (off + READ_MAX_BYTES).min(body.len()));
    let detail = if stop < body.len() {
        Some(format!("bytes {}-{} of {}, truncated at the {}-byte limit. To read the rest of this line range, call this tool again with the same StartLine and EndLine and ByteOffset={}", off, stop, body.len(), READ_MAX_BYTES, stop))
    } else if off > 0 {
        Some(format!("bytes {}-{} of {}", off, stop, body.len()))
    } else {
        None
    };
    let head = match detail {
        Some(d) => format!("Showing lines {}-{} of {} ({})\n", start, end, total, d),
        None => format!("Showing lines {}-{} of {}\n", start, end, total),
    };
    Ok(head + &body[off..stop])
}

pub fn write_file(env: &Env, a: &Json) -> Result<String, String> {
    let p = path(env, a)?;
    let content = req(a, "Content")?;
    let (over, append) = (flag(a, "Overwrite"), flag(a, "Append"));
    if over && append {
        return Err("Append cannot be combined with Overwrite=true".into());
    }
    let exists = p.exists();
    if exists && p.is_dir() {
        return Err(format!("{} is a directory", p.display()));
    }
    if exists && !over && !append {
        return Err("file already exists".into());
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    if append && exists {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).map_err(|e| e.to_string())?;
        f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
        return Ok("Appended to file.".into());
    }
    std::fs::write(&p, content).map_err(|e| e.to_string())?;
    Ok(if exists { "Overwrote file." } else { "Created file." }.into())
}

pub fn edit_file(env: &Env, a: &Json) -> Result<String, String> {
    let p = path(env, a)?;
    let target = req(a, "Target")?;
    let repl = req(a, "Replacement")?;
    let text = read_text(&p)?;
    if target.is_empty() {
        return Err("Target must not be empty".into());
    }
    let n = text.matches(target).count();
    if n == 0 {
        return Err("target content not found in the file; the Target must exactly match existing file text, including whitespace".into());
    }
    let first = text.find(target).unwrap_or(0);
    let line = text[..first].matches('\n').count() + 1;
    std::fs::write(&p, text.replace(target, repl)).map_err(|e| e.to_string())?;
    let lines = |s: &str| if s.is_empty() { 0 } else { s.split('\n').count() };
    Ok(format!("Made {} replacement{} in {} starting at line {} (+{}/-{} lines).", n, if n == 1 { "" } else { "s" }, p.display(), line, lines(repl) * n, lines(target) * n))
}

fn call_mcp_tool(env: &Env, a: &Json) -> Result<String, String> {
    let server = req(a, "ServerName")?;
    let tool = req(a, "ToolName")?;
    let args = match a.get("Arguments") {
        Some(Json::Str(s)) if !s.trim().is_empty() => Json::parse(s).map_err(|e| format!("Arguments is not valid JSON: {}", e))?,
        Some(o @ Json::Obj(_)) => o.clone(),
        _ => Json::obj(),
    };
    let m = env.cfg.mcp.list.iter().find(|m| m.name == server).ok_or_else(|| format!("MCP server {} not found", server))?;
    if !m.tools.iter().any(|t| t.raw == tool) {
        return Err(format!("tool {} not found on MCP server {}", tool, server));
    }
    let r = m.call(tool, args, env.abort)?;
    if r.is_error {
        Err(r.text)
    } else {
        Ok(r.text)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sub::Hub;

    pub fn with_env<T>(f: impl FnOnce(&Env, &Path) -> T) -> T {
        let dir = std::env::temp_dir().join(format!("mh-agy-t-{:x}", mh_core::util::rand64()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Arc::new(Cfg::new(Arc::new(crate::agent::tests::Dummy), dir.clone(), dir.join("app")));
        let hub = Hub::new(cfg.clone(), false);
        let inbox = Inbox::new();
        let abort = AtomicBool::new(false);
        let env = Env { cfg: &cfg, hub: &hub, agent: "root", inbox: &inbox, cwd: &dir, abort: &abort };
        let r = f(&env, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    fn args(pairs: &[(&str, Json)]) -> Json {
        let mut o = Json::obj();
        for (k, v) in pairs {
            o.set(k, v.clone());
        }
        o
    }

    #[test]
    fn file_tools_speak_agy() {
        with_env(|env, dir| {
            let h = dir.join("hello.txt").to_string_lossy().into_owned();
            std::fs::write(&h, "hello world\n").unwrap();
            assert_eq!(read_file(env, &args(&[("Path", h.as_str().into())])).unwrap(), "Showing lines 1-1 of 1\n1: hello world");
            assert_eq!(read_file(env, &args(&[("Path", "missing.txt".into())])).unwrap_err(), "file does not exist");
            assert_eq!(edit_file(env, &args(&[("Path", h.as_str().into()), ("Target", "hello world".into()), ("Replacement", "hello gemini".into())])).unwrap(), format!("Made 1 replacement in {} starting at line 1 (+1/-1 lines).", h));
            assert_eq!(std::fs::read_to_string(&h).unwrap(), "hello gemini\n");
            assert!(edit_file(env, &args(&[("Path", h.as_str().into()), ("Target", "nothere".into()), ("Replacement", "x".into())])).unwrap_err().starts_with("target content not found"));
            let n = dir.join("new.txt").to_string_lossy().into_owned();
            assert_eq!(write_file(env, &args(&[("Path", n.as_str().into()), ("Content", "abc".into()), ("Overwrite", true.into())])).unwrap(), "Created file.");
            assert_eq!(write_file(env, &args(&[("Path", n.as_str().into()), ("Content", "abc".into())])).unwrap_err(), "file already exists");
        });
    }

    #[test]
    fn read_file_truncates_and_pages() {
        with_env(|env, dir| {
            let p = dir.join("big.txt");
            let line = "x".repeat(99);
            std::fs::write(&p, (0..1000).map(|_| line.as_str()).collect::<Vec<_>>().join("\n")).unwrap();
            let ps = p.to_string_lossy().into_owned();
            let r = read_file(env, &args(&[("Path", ps.as_str().into())])).unwrap();
            assert!(r.starts_with("Showing lines 1-460 of 1000 (bytes 0-46080 of ") || r.starts_with("Showing lines 1-800 of 1000 (bytes 0-46080 of "), "{}", &r[..80]);
            assert!(read_file(env, &args(&[("Path", ps.as_str().into()), ("ByteOffset", Json::Num(-1.0))])).unwrap_err().contains("must be non-negative"));
            let r = read_file(env, &args(&[("Path", ps.as_str().into()), ("StartLine", 10u64.into()), ("EndLine", 11u64.into())])).unwrap();
            assert!(r.starts_with("Showing lines 10-11 of 1000\n10: x"));
        });
    }
}
