//! `run_shell_command` (tools/shell.ts, non-interactive child_process path): `bash -c` with the
//! background-PID wrapper, its own process group, stdout and stderr interleaved in arrival order,
//! ANSI stripped and trimmed, the `Output:` / `Exit Code:` / `Signal:` / `Background PIDs:` /
//! `Process Group PGID:` report wrapped in `<untrusted_context>`, a 300 s no-output timeout, and
//! the 20/80 head/tail cut over the threshold. `is_background` detaches the command and reports
//! "moved to background" (what gemini-cli shows the model in this mode, finished or not).

use crate::tools::{self, b, check_access, n, s, Ctx, Out};
use mh_core::json::Json;
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;

#[cfg(unix)]
const INACTIVITY_MS: u64 = 300_000;

/// `wrapUntrusted`
#[cfg(unix)]
fn wrap(text: &str, remote: bool) -> String {
    let open = if remote { "<untrusted_context source=\"shell_remote\">" } else { "<untrusted_context>" };
    format!("{}\n{}\n</untrusted_context>", open, text.replace("</untrusted_context>", "&lt;/untrusted_context&gt;"))
}

/// The command's root words, skipping `VAR=value` prefixes and `sudo`/`env`/`exec` wrappers.
fn root_command(cmd: &str) -> String {
    for w in cmd.split_whitespace() {
        if w.contains('=') && !w.starts_with('=') && !w.starts_with('-') {
            continue;
        }
        if ["sudo", "env", "exec", "command", "nohup", "time"].contains(&w) || w.starts_with('-') {
            continue;
        }
        return w.rsplit('/').next().unwrap_or(w).to_string();
    }
    String::new()
}

/// `stripAnsi`
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' || c == '\u{9b}' {
            match if c == '\u{9b}' { Some('[') } else { it.next() } {
                Some('[') => {
                    while let Some(&x) = it.peek() {
                        it.next();
                        if ('@'..='~').contains(&x) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(x) = it.next() {
                        if x == '\x07' {
                            break;
                        }
                        if x == '\x1b' {
                            if it.peek() == Some(&'\\') {
                                it.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) | None => {}
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `formatTruncatedToolOutput` (20% head, 80% tail).
pub fn cut_head_tail(text: &str, threshold: usize, file: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let head = threshold / 5;
    let tail = threshold - head;
    let omitted = chars.len().saturating_sub(head + tail);
    let h: String = chars[..head.min(chars.len())].iter().collect();
    let t: String = chars[chars.len().saturating_sub(tail)..].iter().collect();
    format!(
        "Output too large. Showing first {} and last {} characters. For full output see: {}\n{}\n\n... [{} characters omitted] ...\n\n{}",
        tools::thousands(head),
        tools::thousands(tail),
        file,
        h,
        tools::thousands(omitted),
        t
    )
}

pub fn run_shell_command(ctx: &Ctx, a: &Json, call_id: &str, abort: &AtomicBool) -> Out {
    let command = s(a, "command").unwrap_or("");
    if command.trim().is_empty() {
        return Out::err("Command cannot be empty.");
    }
    let cwd = match s(a, "dir_path").filter(|d| !d.is_empty()) {
        Some(d) => tools::resolve(&ctx.workdir, d),
        None => ctx.workdir.clone(),
    };
    if let Err(e) = check_access(ctx, &cwd) {
        return Out::err(e);
    }
    let root = root_command(command);
    if root == "gemini" {
        return Out::err("Tool Error: Do not invoke interactive 'gemini' or 'gemini config' via the Shell tool. Use built-in slash commands (/model, /settings) or inform the user how to change their setting.");
    }
    let remote = ["curl", "wget", "gh", "ssh"].contains(&root.as_str());
    #[cfg(unix)]
    {
        let r = if b(a, "is_background").unwrap_or(false) { background(command, &cwd, n(a, "delay_ms").unwrap_or(200)) } else { foreground(command, &cwd, abort) };
        match r {
            Err(e) => Out::err(e),
            Ok(text) => {
                let text = wrap(&text, remote);
                let th = ctx.shell_threshold.get();
                if th > 0 && text.chars().count() > th {
                    let file = tools::save_output(ctx, "run_shell_command", call_id, &text);
                    Out::ok(cut_head_tail(&text, th, &file))
                } else {
                    Out::ok(text)
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (abort, call_id, remote, b(a, "is_background"), n(a, "delay_ms"));
        Out::err("run_shell_command is only implemented for Unix-like systems")
    }
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn bash() -> String {
    for p in ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"] {
        if std::path::Path::new(p).exists() {
            return p.into();
        }
    }
    "bash".into()
}

#[cfg(unix)]
fn command(cmd: &str, cwd: &std::path::Path, pidfile: &std::path::Path) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut t = cmd.trim().to_string();
    if t.ends_with('\\') {
        t.push(' ');
    }
    let q = format!("'{}'", pidfile.display().to_string().replace('\'', "'\\''"));
    let wrapped = format!("_bgpids_file={}\n(\n  trap 'jobs -p > \"$_bgpids_file\"' EXIT\n{}\n)\n__code=$?\nexit $__code", q, t);
    let mut c = std::process::Command::new(bash());
    c.arg("-c").arg(wrapped).current_dir(cwd).env("PAGER", "cat").env("GIT_PAGER", "cat").env("GEMINI_CLI", "1").stdin(std::process::Stdio::null());
    c.process_group(0);
    mh_tools::apply_path(&mut c);
    c
}

#[cfg(unix)]
fn temp_pidfile() -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("gemini-shell-{:08x}", mh_core::util::rand64() as u32));
    let _ = std::fs::create_dir_all(&dir);
    (dir.join("bgpids.tmp"), dir)
}

#[cfg(unix)]
fn background(cmd: &str, cwd: &std::path::Path, delay_ms: u64) -> Result<String, String> {
    let (pidfile, _dir) = temp_pidfile();
    let mut c = command(cmd, cwd, &pidfile);
    c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let mut child = c.spawn().map_err(|e| spawn_err(&e))?;
    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(format!("Command moved to background (PID: {}). Output hidden. Press Ctrl+B to view.", pid))
}

#[cfg(unix)]
fn spawn_err(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("spawn {} ENOENT", bash())
    } else {
        format!("spawn {} {}", bash(), e)
    }
}

#[cfg(unix)]
fn foreground(cmd: &str, cwd: &std::path::Path, abort: &AtomicBool) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    let (pidfile, tmpdir) = temp_pidfile();
    let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let mut c = command(cmd, cwd, &pidfile);
    c.stdout(writer.try_clone().map_err(|e| e.to_string())?).stderr(writer);
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmpdir);
            return Err(spawn_err(&e));
        }
    };
    drop(c);
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(k) => {
                    if tx.send(buf[..k].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut out: Vec<u8> = Vec::new();
    let mut last = std::time::Instant::now();
    let mut why: Option<&str> = None;
    let mut status = None;
    let kill_group = |sig: i32| unsafe {
        kill(-(pid as i32), sig);
    };
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(chunk) => {
                out.extend_from_slice(&chunk);
                if out.len() > 16 * 1024 * 1024 {
                    let drop_n = out.len() - 16 * 1024 * 1024;
                    out.drain(..drop_n);
                }
                last = std::time::Instant::now();
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if status.is_none() {
                    status = child.wait().ok();
                }
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if status.is_none() {
            if let Ok(Some(st)) = child.try_wait() {
                status = Some(st);
                // background grandchildren may keep the pipe open; drain what is buffered and go
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
                while let Ok(chunk) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                    out.extend_from_slice(&chunk);
                }
                break;
            }
        }
        if why.is_none() {
            if abort.load(Ordering::Relaxed) {
                why = Some("abort");
            } else if last.elapsed().as_millis() as u64 >= INACTIVITY_MS {
                why = Some("timeout");
            }
            if why.is_some() {
                kill_group(15);
                std::thread::sleep(std::time::Duration::from_millis(200));
                kill_group(9);
                status = child.wait().ok();
                while let Ok(chunk) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    out.extend_from_slice(&chunk);
                }
                break;
            }
        }
    }
    let bg: Vec<String> = std::fs::read_to_string(&pidfile).unwrap_or_default().split_whitespace().filter(|p| *p != pid.to_string()).map(String::from).collect();
    let _ = std::fs::remove_dir_all(&tmpdir);
    let output = if tools::looks_binary(&out[..out.len().min(4096)]) && out[..out.len().min(4096)].contains(&0) { String::new() } else { strip_ansi(&String::from_utf8_lossy(&out)).trim().to_string() };
    if let Some(w) = why {
        let mut t = if w == "timeout" { format!("Command was automatically cancelled because it exceeded the timeout of {:.1} minutes without output.", INACTIVITY_MS as f64 / 60000.0) } else { "Command was cancelled by user before it could complete.".to_string() };
        if output.trim().is_empty() {
            t.push_str(" There was no output before it was cancelled.");
        } else {
            t.push_str(&format!(" Below is the output before it was cancelled:\n{}", output));
        }
        return Ok(t);
    }
    let mut parts = vec![format!("Output: {}", if output.is_empty() { "(empty)" } else { &output })];
    if let Some(st) = status {
        if let Some(code) = st.code().filter(|&c| c != 0) {
            parts.push(format!("Exit Code: {}", code));
        }
        if let Some(sig) = st.signal() {
            parts.push(format!("Signal: {}", sig));
        }
    }
    if !bg.is_empty() {
        parts.push(format!("Background PIDs: {}", bg.join(", ")));
    }
    parts.push(format!("Process Group PGID: {}", pid));
    Ok(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(root_command("sudo curl -s x"), "curl");
        assert_eq!(root_command("FOO=1 /usr/bin/wget x"), "wget");
        assert_eq!(wrap("a</untrusted_context>b", false), "<untrusted_context>\na&lt;/untrusted_context&gt;b\n</untrusted_context>");
        let t = cut_head_tail(&"x".repeat(50000), 40000, "/f");
        assert!(t.starts_with("Output too large. Showing first 8,000 and last 32,000 characters. For full output see: /f\n"));
        assert!(t.contains("\n\n... [10,000 characters omitted] ...\n\n"));
    }

    #[cfg(unix)]
    #[test]
    fn runs_like_gemini_cli() {
        let a = AtomicBool::new(false);
        let d = std::env::temp_dir();
        let r = foreground("echo out; echo err >&2; exit 3", &d, &a).unwrap();
        assert!(r.starts_with("Output: out\nerr\nExit Code: 3\nProcess Group PGID: "), "{}", r);
        let r = foreground("printf '  a  \\n\\n\\n'", &d, &a).unwrap();
        assert!(r.starts_with("Output: a\nProcess Group PGID: "), "{}", r);
        let r = foreground("kill -TERM $$", &d, &a).unwrap();
        assert!(r.starts_with("Output: (empty)\nSignal: 15\n"), "{}", r);
        let r = foreground("nonexistent_cmd_xyz", &d, &a).unwrap();
        // bash reports the error with a line number that depends on how the
        // wrapper script is laid out and on the bash version (3.2 on macOS says
        // "line 3", 5.2 on Linux counts differently), so don't pin it.
        assert!(r.contains(": nonexistent_cmd_xyz: command not found\nExit Code: 127"), "{}", r);
    }
}
