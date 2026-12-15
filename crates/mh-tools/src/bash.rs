//! bash tool: `bash -c` in a fresh process group, stdout/stderr tails, dsh result markers.
//! Every call registers its process as a background job (dsh tool-bash with dsh-tool-jobs):
//! `run_in_background` returns the job id at once; a foreground call waits up to its timeout
//! (default 60 s) and is then promoted to a background job instead of being killed.
//!
//! On Windows dsh mounts `dsh-tool-pwsh` + `dsh-pwsh-local` instead of the bash pair
//! (dsh-base cordis.patch.yml: `tool-bash` disabled on win32, `tool-pwsh` enabled only there), and
//! so do we: the same tool under the name `pwsh` with its own texts (`pwsh_def`, `PWSH_SECTION`),
//! run as `pwsh -NoLogo -NoProfile -NonInteractive -Command <UTF-8 preamble><command>`.

use crate::{jobs, Ctx};
use mh_core::json::Json;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The shell tool's name, which is also its job kind (`bash-…` / `pwsh-…` job ids).
#[cfg(not(windows))]
pub const NAME: &str = "bash";
#[cfg(windows)]
pub const NAME: &str = "pwsh";

/// dsh-tool-bash's system-prompt section (TOOL_BASH, 1000) and dsh-tool-pwsh's (TOOL_PWSH, 1010):
/// nothing sits between the two orders, so one takes the other's place.
pub const BASH_SECTION: &str = "Check the [exit code: N] marker on every bash result; investigate failures before moving on.";
pub const PWSH_SECTION: &str = "Non-zero exits are reported as `[exit code: N]` markers; investigate failures before moving on. On Windows a killed process settles as `[exit code: 1]` without a signal marker; treat a bare exit 1 after an interruption as a termination, not a command failure.";

/// dsh-tool-pwsh `pwshDescription(false)` (no Windows sandbox) without the file-sandbox sentence,
/// which this agent drops from the bash description too (it has no sandbox).
const PWSH_DESCRIPTION: &str = "Execute a PowerShell command (`pwsh -Command`) and return its stdout/stderr. Each call runs in a fresh pwsh process; pass `workdir` instead of using `cd`. Paths use native Windows form (`C:\\...`); read environment variables with `$env:NAME`. Managed `$env:DSH_*` variables expose current harness environment facts. Long output is truncated to its tail; the full output is saved to a file whose path is reported when available. On Windows a force-killed command settles as `[exit code: 1]` without a signal marker — treat it as an interruption, not a command failure. Provide `description` before `command` in the arguments. Before any delete or move, verify that the resolved absolute target path is the intended one; never run it against a computed path you have not checked. Do not assign to automatic variables such as `$HOME`; variable names are case-insensitive, so `$home` is the same read-only variable.";

/// The `pwsh` tool definition from the `bash` one (dsh-tool-pwsh's parameters are dsh-tool-bash's
/// with two descriptions changed).
pub fn pwsh_def(bash: &mh_core::msg::ToolDef) -> mh_core::msg::ToolDef {
    let schema = bash
        .schema
        .to_string()
        .replacen("\"The bash command to execute.\"", "\"The PowerShell command to execute.\"", 1)
        .replacen("\\\"npm install\\\" → \\\"Install package dependencies\\\"", "\\\"Get-Process\\\" → \\\"List running processes\\\"", 1);
    mh_core::msg::ToolDef { name: "pwsh".into(), description: PWSH_DESCRIPTION.into(), schema: Json::parse(&schema).expect("pwsh schema") }
}

/// dsh-pwsh-local `ENCODING_PREAMBLE`: UTF-8 output also from Windows PowerShell 5.1.
#[cfg_attr(not(windows), allow(dead_code))]
const PWSH_PREAMBLE: &str = "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [System.Text.UTF8Encoding]::new($false); ";

/// dsh-pwsh-local `candidatePwshPaths`: PowerShell 7's install, `pwsh.exe` on PATH (e.g. the
/// Microsoft Store alias), then Windows PowerShell 5.1.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn pwsh_candidates(var: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let join = |d: &str, f: &str| format!("{}\\{}", d.trim_end_matches(['\\', '/']), f);
    let pf = var("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
    let root = var("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let mut v = vec![join(&pf, "PowerShell\\7\\pwsh.exe")];
    for e in var("PATH").unwrap_or_default().split(';') {
        let t = e.trim().trim_start_matches('"').trim_end_matches('"');
        if !t.is_empty() {
            v.push(join(t, "pwsh.exe"));
        }
    }
    v.push(join(&root, "System32\\WindowsPowerShell\\v1.0\\powershell.exe"));
    v
}

/// dsh-pwsh-local `resolvePwshPath`: the first candidate that exists (lstat: the Store alias is a
/// reparse point), else `pwsh` from PATH.
#[cfg(windows)]
fn pwsh_path() -> String {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        pwsh_candidates(&|k| std::env::var(k).ok())
            .into_iter()
            .find(|c| std::fs::symlink_metadata(c).map(|m| m.is_file() || m.file_type().is_symlink()).unwrap_or(false))
            .unwrap_or_else(|| "pwsh".into())
    })
    .clone()
}

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const TAIL_BYTES: usize = 64_000;
const MAX_KEEP: usize = 64 << 20;

fn kill_tree(child: &mut std::process::Child) {
    jobs::signal_group(child.id() as i32, 9);
    let _ = child.kill();
}

struct Stream {
    buf: Arc<Mutex<Vec<u8>>>,
    h: std::thread::JoinHandle<()>,
}

fn pump<R: Read + Send + 'static>(mut r: R) -> Stream {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let b2 = buf.clone();
    let h = std::thread::spawn(move || {
        let mut chunk = [0u8; 16384];
        loop {
            match r.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut b = b2.lock().unwrap();
                    if b.len() < MAX_KEEP {
                        b.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
    });
    Stream { buf, h }
}

fn stream_text(ctx: &Ctx, all: &[u8], label: &str) -> String {
    if all.len() <= TAIL_BYTES {
        return String::from_utf8_lossy(all).to_string();
    }
    let tail = String::from_utf8_lossy(&all[all.len() - TAIL_BYTES..]).to_string();
    let spill = ctx.spill(&format!("{}-{}.log", NAME, label), &String::from_utf8_lossy(all));
    format!("{}\n[output truncated; full output: {}]", tail, spill.as_deref().unwrap_or("(unavailable)"))
}

pub fn run(ctx: &Ctx, args: &Json, abort: &AtomicBool) -> Result<String, String> {
    let command = args.str("command").unwrap_or("");
    if command.trim().is_empty() {
        return Err("invalid command: expected a non-empty string".into());
    }
    if args.str("description").map(|d| d.trim().is_empty()).unwrap_or(true) {
        return Err("invalid description: expected a non-empty string".into());
    }
    let timeout_ms = match args.num("timeoutMs") {
        Some(t) if t <= 0.0 => return Err(format!("invalid timeoutMs: expected a positive number, got {}", Json::Num(t).to_string())),
        Some(t) => (t as u64).min(MAX_TIMEOUT_MS),
        None => DEFAULT_TIMEOUT_MS,
    };
    let background = args.get("run_in_background").and_then(|b| b.as_bool()) == Some(true);
    if background && abort.load(Ordering::Relaxed) {
        return Err("tool call aborted".into());
    }
    let dir = args.str("workdir").map(|w| ctx.resolve(w)).unwrap_or_else(|| ctx.cwd());
    // dsh-pwsh-local: the command is one argv element after -Command; no TERM (a POSIX notion)
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new(pwsh_path());
        c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]).arg(format!("{}{}", PWSH_PREAMBLE, command));
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("bash");
        c.arg("-c").arg(command);
        use std::os::unix::process::CommandExt;
        c.process_group(0);
        c.env("TERM", "dumb");
        c
    };
    crate::apply_path(&mut cmd);
    cmd.current_dir(&dir)
        .env("NO_COLOR", "1")
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("DSH_WORKSPACE", &ctx.workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("subprocess failed before reporting an outcome: {}", e))?;
    let pgid = child.id() as i32;
    jobs::track(pgid);
    let out = pump(child.stdout.take().unwrap());
    let err = pump(child.stderr.take().unwrap());
    let job = match ctx.jobs.admit(NAME, command, pgid, out.buf.clone(), err.buf.clone()) {
        Ok(j) => j,
        Err(e) if background => {
            kill_tree(&mut child);
            let _ = child.wait();
            jobs::untrack(pgid);
            return Err(e);
        }
        // dsh: registration refused -> foreground with the timeout kill instead
        Err(_) => return Ok(foreground_kill(ctx, child, out, err, timeout_ms, abort)),
    };
    let exit: Arc<Mutex<Option<(Option<i32>, Option<i32>)>>> = Arc::new(Mutex::new(None));
    {
        let (job, registry, exit) = (job.clone(), ctx.jobs.clone(), exit.clone());
        std::thread::spawn(move || {
            let st = child.wait().ok();
            // Background grandchildren may hold the pipes open; don't wait on them forever.
            let deadline = Instant::now() + Duration::from_secs(2);
            while (!out.h.is_finished() || !err.h.is_finished()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            jobs::untrack(pgid);
            let (code, sig) = split_status(st.as_ref());
            *exit.lock().unwrap() = Some((code, sig));
            registry.settle(&job, jobs::Outcome { code, signal: sig.map(sig_name) });
        });
    }
    if background {
        return Ok(format!("started background job {}", job.id));
    }
    let settled = job.wait(Duration::from_millis(timeout_ms), Some(abort));
    let mut stopped = false;
    if !settled && abort.load(Ordering::Relaxed) {
        // stop on this call's own account and stay on it until it settles: no notice follows
        job.quiet();
        job.kill(Some("tool call aborted"), false);
        job.wait(Duration::from_secs(10), None);
        stopped = true;
    } else if !settled {
        let so_far = job.read(ctx);
        return Ok(format!(
            "{}[still running after {}ms; moved to background job {}]\nThe command keeps running in the background. You will be notified when it finishes; read newer output with job_output, stop it with job_kill.",
            if so_far.is_empty() { String::new() } else if so_far.ends_with('\n') { so_far } else { format!("{}\n", so_far) },
            timeout_ms,
            job.id
        ));
    }
    ctx.jobs.remove(&job.id);
    let (code, sig) = exit.lock().unwrap().unwrap_or((None, None));
    let o = job.out.lock().unwrap().clone();
    let e = job.err.lock().unwrap().clone();
    Ok(render(ctx, &o, &e, false, 0, stopped, code, sig))
}

fn split_status(s: Option<&std::process::ExitStatus>) -> (Option<i32>, Option<i32>) {
    match s {
        Some(s) => {
            #[cfg(unix)]
            let sig = {
                use std::os::unix::process::ExitStatusExt;
                s.signal()
            };
            #[cfg(not(unix))]
            let sig: Option<i32> = None;
            (s.code(), sig)
        }
        None => (None, None),
    }
}

/// Foreground run killed at the timeout (dsh's path when no job can be registered).
fn foreground_kill(ctx: &Ctx, mut child: std::process::Child, out: Stream, err: Stream, timeout_ms: u64, abort: &AtomicBool) -> String {
    let pgid = child.id() as i32;
    let start = Instant::now();
    let mut timed_out = false;
    let mut stopped = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            timed_out = true;
            kill_tree(&mut child);
            break child.wait().ok();
        }
        if abort.load(Ordering::Relaxed) {
            stopped = true;
            kill_tree(&mut child);
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    jobs::untrack(pgid);
    let deadline = Instant::now() + Duration::from_secs(2);
    while (!out.h.is_finished() || !err.h.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let o = out.buf.lock().unwrap().clone();
    let e = err.buf.lock().unwrap().clone();
    let (code, sig) = split_status(status.as_ref());
    render(ctx, &o, &e, timed_out, timeout_ms, stopped, code, sig)
}

/// dsh renderResult: stdout, a marked stderr section, then the exit-status markers.
#[allow(clippy::too_many_arguments)]
fn render(ctx: &Ctx, o: &[u8], e: &[u8], timed_out: bool, timeout_ms: u64, stopped: bool, code: Option<i32>, signal: Option<i32>) -> String {
    let mut body = stream_text(ctx, o, "stdout");
    let errt = stream_text(ctx, e, "stderr");
    if !errt.is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str("[stderr]\n");
        body.push_str(&errt);
    }
    if body.is_empty() {
        body = "(no output)".into();
    }
    let mut markers = Vec::new();
    if timed_out {
        markers.push(format!("[timed out after {}ms]", timeout_ms));
    }
    if stopped {
        markers.push("[stopped: aborted by user]".to_string());
    }
    if let Some(sig) = signal {
        markers.push(format!("[killed by signal: {}]", sig_name(sig)));
    } else if code != Some(0) {
        markers.push(format!("[exit code: {}]", code.map(|c| c.to_string()).unwrap_or("null".into())));
    }
    if markers.is_empty() {
        return body;
    }
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body + &markers.join("\n")
}

fn sig_name(s: i32) -> String {
    match s {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        6 => "SIGABRT".into(),
        9 => "SIGKILL".into(),
        11 => "SIGSEGV".into(),
        13 => "SIGPIPE".into(),
        15 => "SIGTERM".into(),
        n => format!("{}", n),
    }
}

#[cfg(test)]
mod pwsh_tests {
    use super::*;

    #[test]
    fn pwsh_candidate_order() {
        let env = |k: &str| match k {
            "ProgramFiles" => Some("D:\\PF".to_string()),
            "PATH" => Some("C:\\a; \"C:\\b c\\\";;".to_string()),
            _ => None,
        };
        assert_eq!(
            pwsh_candidates(&env),
            vec!["D:\\PF\\PowerShell\\7\\pwsh.exe", "C:\\a\\pwsh.exe", "C:\\b c\\pwsh.exe", "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"]
        );
    }
}
