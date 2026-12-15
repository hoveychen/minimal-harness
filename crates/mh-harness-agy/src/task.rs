//! `run_command` and `manage_task`: every command runs in its own shell (`$SHELL -c`, its own
//! process group) and logs to `<appDataDir>/brain/<conversation>/.system_generated/tasks/task-<step>.log`;
//! one that is still running after `WaitMsBeforeAsync` becomes the background task
//! `<conversation>/task-<step>` (the step index of its tool call). Its owner gets a
//! `<SYSTEM_MESSAGE>` from the task when it ends (priority high), when the model killed it (low),
//! and when it outlives `NotificationTimeoutSeconds` (high). Texts as captured from agy 1.5.12
//! (UPSTREAM.md). agy runs commands on a PTY (`\r\n` line ends, terminal input); here stdout
//! and stderr are pipes merged into one buffer.

use crate::prompt::{self, PRIORITY_HIGH, PRIORITY_LOW};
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
    /// `toolSummary` of the call.
    pub summary: String,
    pub step: usize,
    /// Unix micros.
    pub started: u64,
    pub daemon: bool,
    log: std::path::PathBuf,
    pub log_uri: String,
    /// Unix seconds of the last output (or the start).
    progress: std::sync::atomic::AtomicU64,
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

    /// agy's task record (`manage_task` list, and with `stepIndex` / `isDaemon` the checkpoint).
    fn record(&self, snapshot: bool) -> Json {
        let mut j = Json::obj().with("taskId", self.id.as_str()).with("toolName", "run_command").with("toolSummary", self.summary.as_str()).with("description", self.cmd.as_str());
        if snapshot {
            j = j.with("startTime", prompt::utc_proto(self.started)).with("stepIndex", self.step).with("logUri", self.log_uri.as_str());
            if self.daemon {
                j = j.with("isDaemon", true);
            }
        } else {
            j = j.with("startTime", prompt::rfc3339((self.started / 1_000_000) as i64, 0, true)).with("logUri", self.log_uri.as_str());
        }
        j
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
        self.list.lock().unwrap().iter().rev().find(|t| t.id == id && t.owner == owner).cloned()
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

    /// The checkpoint's `# Running Background Tasks` entries of `owner` (protojson, one per task;
    /// the separator between several is inferred).
    pub fn snapshot(&self, owner: &str) -> Option<String> {
        let v = self.running(owner);
        if v.is_empty() {
            return None;
        }
        Some(v.iter().map(|t| prompt::protojson(&t.record(true), 0)).collect::<Vec<_>>().join("\n"))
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
            t.progress.store(prompt::now_secs() as u64, Ordering::SeqCst);
            let mut o = t.out.lock().unwrap();
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(&t.log) {
                let _ = f.write_all(&buf[..n]);
            }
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

/// What a command is started with.
pub struct Spec<'a> {
    pub owner: &'a str,
    pub cmdline: &'a str,
    pub summary: &'a str,
    pub step: usize,
    pub daemon: bool,
}

pub fn spawn(tasks: &Arc<Tasks>, app_data_dir: &std::path::Path, inbox: &Arc<Inbox>, sp: &Spec, cwd: &std::path::Path) -> Result<Arc<Task>, String> {
    let (owner, cmdline, daemon) = (sp.owner, sp.cmdline, sp.daemon);
    let dir = app_data_dir.join("brain").join(owner).join(".system_generated").join("tasks");
    let _ = std::fs::create_dir_all(&dir);
    let log = dir.join(format!("task-{}.log", sp.step));
    let _ = std::fs::write(&log, b"");
    let mut c = shell(cmdline);
    c.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    mh_tools::apply_path(&mut c);
    let mut child: Child = c.spawn().map_err(|e| format!("failed to start command: {}", e))?;
    let pgid = child.id() as i32;
    mh_tools::jobs::track(pgid);
    let t = Arc::new(Task {
        id: format!("{}/task-{}", owner, sp.step),
        cmd: cmdline.to_string(),
        owner: owner.to_string(),
        summary: sp.summary.to_string(),
        step: sp.step,
        started: prompt::now_micros(),
        daemon,
        log_uri: prompt::file_uri(&log),
        log,
        progress: std::sync::atomic::AtomicU64::new(prompt::now_secs() as u64),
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
            w.inbox.message(&w.id, PRIORITY_HIGH, &format!("Task id {} finished with result:\n{}\nLog: {}", quote(&w.id), w.result(code), w.log_uri));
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
    let sp = Spec { owner: env.agent, cmdline: cmd, summary: s(a, "toolSummary").unwrap_or(""), step: env.step, daemon };
    let t = spawn(&tasks, &env.cfg.app_data_dir, env.inbox, &sp, env.cwd)?;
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
                w.inbox.message(&w.id, PRIORITY_HIGH, &format!("Background command is still running after {}s: {}", n, w.cmd));
            }
        });
    }
    // agy: no Created At / Completed At stamp on this one
    Ok(format!("{}Tool is running as a background task with task id: {}\nTask logs are available at: {}", crate::tools::UNSTAMPED, t.id, t.log_uri))
}

pub fn manage_task(env: &Env, a: &Json) -> Result<String, String> {
    let action = s(a, "Action").filter(|x| !x.is_empty()).ok_or("Action is required")?;
    let tasks = &env.hub.tasks;
    if action == "list" {
        let v = tasks.running(env.agent);
        if v.is_empty() {
            // binary string; not captured
            return Ok("No background tasks are currently running.".into());
        }
        return Ok(format!("You have {} background task(s) currently running:\n{}", v.len(), prompt::go_json(&Json::Arr(v.iter().map(|t| t.record(false)).collect()))));
    }
    let id = s(a, "TaskId").filter(|x| !x.is_empty()).ok_or("TaskId is required")?;
    let t = tasks.get(env.agent, id).ok_or_else(|| format!("task {} not found", quote(id)))?;
    match action {
        "status" => {
            // captured for a finished task (DONE); RUNNING / CANCELED and the empty-log text are inferred
            let state = if t.killed.load(Ordering::SeqCst) {
                "CANCELED"
            } else if t.running() {
                "RUNNING"
            } else {
                "DONE"
            };
            let log = t.output();
            let log = if log.is_empty() { "*No log output recorded yet.*".to_string() } else { log };
            let ago = (prompt::now_secs() as u64).saturating_sub(t.progress.load(Ordering::SeqCst));
            Ok(format!("Task: {}\nStatus: {}\nLog: {}\nLog output:\n{}\nLast progress: {} ago\n", t.id, state, t.log_uri, log, prompt::go_duration(ago)))
        }
        "kill" => {
            if !t.running() {
                return Err(format!("task {} is not running", quote(id)));
            }
            t.kill();
            if t.background.load(Ordering::SeqCst) {
                t.inbox.message(&t.id, PRIORITY_LOW, &format!("Task id {} was canceled with result:\nTool execution was canceled\nLog: {}", quote(&t.id), t.log_uri));
            }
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
            let r = run_command(env, &Json::obj().with("CommandLine", "read x; echo got $x; exit 3").with("WaitMsBeforeAsync", 500u64).with("toolSummary", "Read & echo")).unwrap();
            let id = env.hub.tasks.running("root")[0].id.clone();
            assert_eq!(id, "root/task-7");
            let uri = env.hub.tasks.running("root")[0].log_uri.clone();
            assert!(uri.starts_with("file://") && uri.ends_with("/app/brain/root/.system_generated/tasks/task-7.log"), "{}", uri);
            assert_eq!(r, format!("{}Tool is running as a background task with task id: root/task-7\nTask logs are available at: {}", crate::tools::UNSTAMPED, uri));
            let l = manage_task(env, &Json::obj().with("Action", "list")).unwrap();
            assert!(l.starts_with("You have 1 background task(s) currently running:\n[{\"taskId\":\"root/task-7\",\"toolName\":\"run_command\",\"toolSummary\":\"Read \\u0026 echo\",\"description\":\"read x; echo got $x; exit 3\",\"startTime\":\""), "{}", l);
            assert_eq!(manage_task(env, &Json::obj().with("Action", "send_input").with("TaskId", id.as_str()).with("Input", "yo\n")).unwrap(), format!("Input sent to task \"{}\".", id));
            for _ in 0..50 {
                if !env.inbox.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let m = env.inbox.take();
            assert!(m[0].contains("sender=root/task-7 priority=MESSAGE_PRIORITY_HIGH content=Task id \"root/task-7\" finished with result:\nCommand exited with code 3.\n\nCommand output:\ngot yo\n\nLog: file://"), "{:?}", m);
            let st = manage_task(env, &Json::obj().with("Action", "status").with("TaskId", "root/task-7")).unwrap();
            assert!(st.starts_with("Task: root/task-7\nStatus: DONE\nLog: file://") && st.contains("\nLog output:\ngot yo\n\nLast progress: ") && st.ends_with("s ago\n"), "{}", st);
            assert_eq!(manage_task(env, &Json::obj().with("Action", "kill")).unwrap_err(), "TaskId is required");
        });
    }
}
