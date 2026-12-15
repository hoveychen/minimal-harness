//! `run_command` and `manage_task`: every command runs in its own shell (`$SHELL -c`, its own
//! process group); one that is still running after `WaitMsBeforeAsync` becomes a background task
//! (`task-<8 hex>`), and its owner gets a `<SYSTEM_MESSAGE>` when it ends (unless the model killed
//! it), or when it outlives `NotificationTimeoutSeconds`. agy runs commands on a PTY (`\r\n`
//! line ends, terminal input); here stdout and stderr are pipes merged into one buffer.

use crate::prompt::{self, PRIORITY_NORMAL};
use crate::tools::{flag, int, req, s, Env};
use crate::Inbox;
use mh_core::json::Json;
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT_DEFAULT_MS: i64 = 5000;
const WAIT_MIN_MS: i64 = 500;
const WAIT_MAX_MS: i64 = 10000;
/// What a command's output keeps (the tail) and shows the model.
const KEEP_BYTES: usize = 256 * 1024;
const SHOW_BYTES: usize = 32 * 1024;

pub struct Task {
    pub id: String,
    pub cmd: String,
    pub owner: String,
    pub started: String,
    pub daemon: bool,
    inbox: Arc<Inbox>,
    pgid: i32,
    stdin: Mutex<Option<ChildStdin>>,
    out: Mutex<Vec<u8>>,
    /// Exit code once it ended.
    code: Mutex<Option<i32>>,
    cv: Condvar,
    background: AtomicBool,
    killed: AtomicBool,
}

impl Task {
    pub fn running(&self) -> bool {
        self.code.lock().unwrap().is_none()
    }

    fn output(&self) -> String {
        let o = self.out.lock().unwrap();
        let start = o.len().saturating_sub(SHOW_BYTES);
        let mut t = String::from_utf8_lossy(&o[start..]).into_owned();
        if start > 0 {
            t = format!("[... earlier output omitted ...]\n{}", t);
        }
        t
    }

    /// Wait up to `ms` for the end; the exit code when it ended.
    fn wait(&self, ms: u64, abort: &AtomicBool) -> Option<i32> {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut g = self.code.lock().unwrap();
        loop {
            if let Some(c) = *g {
                return Some(c);
            }
            let now = Instant::now();
            if now >= end || abort.load(Ordering::Relaxed) {
                return None;
            }
            g = self.cv.wait_timeout(g, (end - now).min(Duration::from_millis(100))).unwrap().0;
        }
    }

    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        mh_tools::jobs::signal_group(self.pgid, 15);
        let pgid = self.pgid;
        let me_done = self.wait(2000, &AtomicBool::new(false)).is_some();
        if !me_done {
            mh_tools::jobs::signal_group(pgid, 9);
        }
    }

    fn result(&self, code: i32) -> String {
        format!("Command exited with code {}.\n\nCommand output:\n{}", code, self.output())
    }
}

/// A session's tasks (every agent's; each sees its own).
#[derive(Default)]
pub struct Tasks {
    list: Mutex<Vec<Arc<Task>>>,
}

impl Tasks {
    pub fn new() -> Arc<Tasks> {
        Arc::new(Tasks::default())
    }

    fn get(&self, owner: &str, id: &str) -> Option<Arc<Task>> {
        self.list.lock().unwrap().iter().find(|t| t.id == id && t.owner == owner).cloned()
    }

    pub fn running(&self, owner: &str) -> Vec<Arc<Task>> {
        self.list.lock().unwrap().iter().filter(|t| t.owner == owner && t.running() && t.background.load(Ordering::SeqCst)).cloned().collect()
    }

    /// A background command that is expected to finish is still running.
    pub fn busy(&self) -> bool {
        self.list.lock().unwrap().iter().any(|t| t.running() && !t.daemon && t.background.load(Ordering::SeqCst))
    }

    pub fn kill_owner(&self, owner: &str) {
        let v: Vec<Arc<Task>> = self.list.lock().unwrap().iter().filter(|t| t.owner == owner && t.running()).cloned().collect();
        for t in v {
            t.kill();
        }
    }

    pub fn teardown(&self) {
        let v: Vec<Arc<Task>> = self.list.lock().unwrap().iter().filter(|t| t.running()).cloned().collect();
        for t in v {
            t.kill();
        }
    }

    /// The `# Running Background Tasks` table rows of `owner` (checkpoint and `list`).
    pub fn table(&self, owner: &str) -> Option<String> {
        let v = self.running(owner);
        if v.is_empty() {
            return None;
        }
        let mut s = "| Start Time | Task ID | Tool | Description |\n| --- | --- | --- | --- |\n".to_string();
        for t in v {
            s.push_str(&format!("| {} | {} | run_command | {} |\n", t.started, t.id, t.cmd.replace('|', "\\|").replace('\n', " ")));
        }
        Some(s)
    }
}

fn shell(cmdline: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.args(["/C", cmdline]);
        c
    }
    #[cfg(not(windows))]
    {
        let sh = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let mut c = Command::new(sh);
        c.args(["-c", cmdline]);
        use std::os::unix::process::CommandExt;
        c.process_group(0);
        c
    }
}

fn pump(mut r: impl Read + Send + 'static, t: Arc<Task>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut o = t.out.lock().unwrap();
            o.extend_from_slice(&buf[..n]);
            if o.len() > KEEP_BYTES * 2 {
                let cut = o.len() - KEEP_BYTES;
                o.drain(..cut);
            }
        }
    })
}

fn quote(s: &str) -> String {
    Json::Str(s.to_string()).to_string()
}

pub fn spawn(tasks: &Arc<Tasks>, owner: &str, inbox: &Arc<Inbox>, cmdline: &str, cwd: &std::path::Path, daemon: bool) -> Result<Arc<Task>, String> {
    let mut c = shell(cmdline);
    c.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    mh_tools::apply_path(&mut c);
    let mut child: Child = c.spawn().map_err(|e| format!("failed to start command: {}", e))?;
    let pgid = child.id() as i32;
    mh_tools::jobs::track(pgid);
    let t = Arc::new(Task {
        id: format!("task-{:08x}", mh_core::util::rand64() as u32),
        cmd: cmdline.to_string(),
        owner: owner.to_string(),
        started: prompt::local_now(),
        daemon,
        inbox: inbox.clone(),
        pgid,
        stdin: Mutex::new(child.stdin.take()),
        out: Mutex::new(Vec::new()),
        code: Mutex::new(None),
        cv: Condvar::new(),
        background: AtomicBool::new(false),
        killed: AtomicBool::new(false),
    });
    let r1 = pump(child.stdout.take().unwrap(), t.clone());
    let r2 = pump(child.stderr.take().unwrap(), t.clone());
    tasks.list.lock().unwrap().push(t.clone());
    let w = t.clone();
    std::thread::spawn(move || {
        let st = child.wait();
        let _ = r1.join();
        let _ = r2.join();
        mh_tools::jobs::untrack(w.pgid);
        let code = st.ok().and_then(|s| s.code()).unwrap_or(-1);
        *w.code.lock().unwrap() = Some(code);
        w.cv.notify_all();
        if w.background.load(Ordering::SeqCst) && !w.killed.load(Ordering::SeqCst) {
            w.inbox.message("system", PRIORITY_NORMAL, &format!("[Task] Background task {} ({}) finished. The command exited with code {}.\n\nCommand output:\n{}", w.id, w.cmd, code, w.output()));
        }
    });
    Ok(t)
}

pub fn run_command(env: &Env, a: &Json) -> Result<String, String> {
    let cmd = req(a, "CommandLine")?;
    if cmd.trim().is_empty() {
        return Err("CommandLine is required".into());
    }
    let wait = int(a, "WaitMsBeforeAsync").unwrap_or(WAIT_DEFAULT_MS).clamp(WAIT_MIN_MS, WAIT_MAX_MS) as u64;
    let daemon = flag(a, "IsDaemon");
    let tasks = env.hub.tasks.clone();
    let t = spawn(&tasks, env.agent, env.inbox, cmd, env.cwd, daemon)?;
    if let Some(code) = t.wait(wait, env.abort) {
        return Ok(t.result(code));
    }
    if env.abort.load(Ordering::Relaxed) {
        t.kill();
        return Err(mh_core::msg::ABORTED.into());
    }
    t.background.store(true, Ordering::SeqCst);
    if let Some(n) = int(a, "NotificationTimeoutSeconds").filter(|n| *n > 0 && !daemon) {
        let w = t.clone();
        std::thread::spawn(move || {
            if w.wait(n as u64 * 1000, &AtomicBool::new(false)).is_none() && !w.killed.load(Ordering::SeqCst) {
                w.inbox.message("system", PRIORITY_NORMAL, &format!("Background command is still running after {}s: {}\n{}", n, w.cmd, w.output()));
            }
        });
    }
    Ok(format!("The command is still running in the background as task {}. The system will notify you when it finishes; use manage_task to check its status, send input, or kill it.\n\nCommand output so far:\n{}", t.id, t.output()))
}

pub fn manage_task(env: &Env, a: &Json) -> Result<String, String> {
    let action = s(a, "Action").filter(|x| !x.is_empty()).ok_or("Action is required")?;
    let tasks = &env.hub.tasks;
    if action == "list" {
        return Ok(tasks.table(env.agent).unwrap_or_else(|| "No background tasks are running.".into()));
    }
    let id = s(a, "TaskId").filter(|x| !x.is_empty()).ok_or("TaskId is required")?;
    let t = tasks.get(env.agent, id).ok_or_else(|| format!("task {} not found", quote(id)))?;
    match action {
        "status" => Ok(match *t.code.lock().unwrap() {
            None => format!("The command is still running.\n\nCommand output:\n{}", t.output()),
            Some(c) => format!("The command exited with code {}.\n\nCommand output:\n{}", c, t.output()),
        }),
        "kill" => {
            if !t.running() {
                return Err(format!("task {} is not running", quote(id)));
            }
            t.kill();
            Ok(format!("Task {} cancelled.", quote(id)))
        }
        "send_input" => {
            let input = s(a, "Input").filter(|x| !x.is_empty()).ok_or("Input is required for send_input action")?;
            let mut g = t.stdin.lock().unwrap();
            let w = g.as_mut().ok_or_else(|| format!("task {} does not accept input", quote(id)))?;
            w.write_all(input.as_bytes()).and_then(|_| w.flush()).map_err(|e| format!("failed to send input: {}", e))?;
            Ok(format!("Input sent to task {}.", quote(id)))
        }
        x => Err(format!("unknown Action {}", quote(x))),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tools::tests::with_env;

    #[test]
    fn foreground_and_background() {
        with_env(|env, _| {
            let r = run_command(env, &Json::obj().with("CommandLine", "echo hi").with("WaitMsBeforeAsync", 5000u64)).unwrap();
            assert_eq!(r, "Command exited with code 0.\n\nCommand output:\nhi\n");
            let r = run_command(env, &Json::obj().with("CommandLine", "read x; echo got $x; exit 3").with("WaitMsBeforeAsync", 500u64)).unwrap();
            assert!(r.contains("still running"), "{}", r);
            let id = env.hub.tasks.running("root")[0].id.clone();
            assert!(manage_task(env, &Json::obj().with("Action", "list")).unwrap().contains(&id));
            assert_eq!(manage_task(env, &Json::obj().with("Action", "send_input").with("TaskId", id.as_str()).with("Input", "yo\n")).unwrap(), format!("Input sent to task \"{}\".", id));
            for _ in 0..50 {
                if !env.inbox.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let m = env.inbox.take();
            assert!(m[0].contains("exited with code 3") && m[0].contains("got yo"), "{:?}", m);
            assert_eq!(manage_task(env, &Json::obj().with("Action", "kill")).unwrap_err(), "TaskId is required");
        });
    }
}
