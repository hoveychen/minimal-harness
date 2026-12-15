//! Background jobs (dsh-jobs-local + dsh-tool-jobs 0.2.1): every bash call registers its
//! process as a job; `run_in_background` returns the id at once, a foreground call that
//! outlives its timeout is promoted to a job. Model-facing texts are dsh's verbatim.
//!
//! - id `bash-` + 16 hex; at most 10 running jobs per agent;
//! - `job_output` reads consume from a per-job model cursor (stdout, then one `[stderr]`
//!   section, then the `[status: …]` line);
//! - a settled job that nobody was waiting on, and that the model did not kill, produces a
//!   completion notice: injected before the agent's next step when it is busy, or opening a
//!   new turn when it is idle (the owner registers a waker).

use crate::Ctx;
use mh_core::json::Json;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const MAX_JOBS_PER_OWNER: usize = 10;
const RETAIN_BYTES: usize = 256 * 1024;
const WAIT_DEFAULT_MS: f64 = 30_000.0;
const WAIT_CAP_MS: f64 = 600_000.0;
const KILL_GRACE: Duration = Duration::from_millis(3000);

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

pub fn signal_group(pgid: i32, sig: i32) {
    #[cfg(unix)]
    unsafe {
        if pgid > 0 {
            kill(-pgid, sig);
        }
    }
    // Windows has no process groups: the tree under the shell goes with taskkill /T, forced for
    // SIGKILL (dsh-subprocess-local `taskkillTree`)
    #[cfg(windows)]
    if pgid > 0 {
        let mut c = std::process::Command::new("taskkill");
        c.args(["/PID", &pgid.to_string(), "/T"]);
        if sig == 9 {
            c.arg("/F");
        }
        let _ = c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pgid, sig);
}

// Process groups of every live bash process, for exit cleanup (readable from a signal handler).
const SLOTS: usize = 128;
static LIVE: [AtomicI32; SLOTS] = [const { AtomicI32::new(0) }; SLOTS];

pub fn track(pgid: i32) {
    for s in LIVE.iter() {
        if s.compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return;
        }
    }
}

pub fn untrack(pgid: i32) {
    for s in LIVE.iter() {
        let _ = s.compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

/// Kill every bash process group still alive (agent exit). Async-signal-safe on Unix.
pub fn kill_all() {
    for s in LIVE.iter() {
        let p = s.swap(0, Ordering::SeqCst);
        if p > 0 {
            signal_group(p, 9);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Running,
    Stopping,
    Completed,
    Killed,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Stopping => "stopping",
            Status::Completed => "completed",
            Status::Killed => "killed",
        }
    }
    pub fn terminal(self) -> bool {
        matches!(self, Status::Completed | Status::Killed)
    }
}

/// How a process ended, as the producer reports it.
pub struct Outcome {
    pub code: Option<i32>,
    pub signal: Option<String>,
}

struct State {
    status: Status,
    detail: Option<String>,
    finished_at: Option<u64>,
    cur_out: usize,
    cur_err: usize,
    waiters: usize,
    kill_reason: Option<String>,
    kill_requested: bool,
    killed_by_model: bool,
    teardown: bool,
}

pub struct Job {
    pub id: String,
    pub kind: &'static str,
    pub label: String,
    pub pgid: i32,
    pub out: Arc<Mutex<Vec<u8>>>,
    pub err: Arc<Mutex<Vec<u8>>>,
    st: Mutex<State>,
    cv: Condvar,
}

impl Job {
    pub fn status(&self) -> Status {
        self.st.lock().unwrap().status
    }

    /// `[status: …]` line.
    pub fn status_line(&self) -> String {
        let s = self.st.lock().unwrap();
        status_line(s.status, s.detail.as_deref())
    }

    /// Block until the job settles, `timeout` passes or `abort` is set. While blocked the
    /// wait counts as awaiting the job, so its settlement produces no notice.
    pub fn wait(&self, timeout: Duration, abort: Option<&AtomicBool>) -> bool {
        self.wait_inner(timeout, abort, true)
    }

    #[doc(hidden)]
    pub fn wait_inner(&self, timeout: Duration, abort: Option<&AtomicBool>, awaits: bool) -> bool {
        let awaits = awaits as usize;
        let deadline = Instant::now() + timeout;
        let mut s = self.st.lock().unwrap();
        if s.status.terminal() {
            return true;
        }
        s.waiters += awaits;
        loop {
            let now = Instant::now();
            if s.status.terminal() || now >= deadline || abort.map(|a| a.load(Ordering::Relaxed)).unwrap_or(false) {
                break;
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            s = self.cv.wait_timeout(s, slice).unwrap().0;
        }
        s.waiters -= awaits;
        s.status.terminal()
    }

    /// The caller collects this job's settlement itself: no completion notice.
    pub fn quiet(&self) {
        self.st.lock().unwrap().killed_by_model = true;
    }

    /// Request cancellation: SIGTERM to the process group, SIGKILL after a 3 s grace.
    pub fn kill(self: &Arc<Self>, reason: Option<&str>, by_model: bool) -> bool {
        {
            let mut s = self.st.lock().unwrap();
            if s.status.terminal() {
                return false;
            }
            s.status = Status::Stopping;
            s.kill_requested = true;
            if let Some(r) = reason {
                s.kill_reason = Some(r.to_string());
            }
            if by_model {
                s.killed_by_model = true;
            }
        }
        signal_group(self.pgid, 15);
        let me = self.clone();
        std::thread::spawn(move || {
            if !me.wait_inner(KILL_GRACE, None, false) {
                signal_group(me.pgid, 9);
            }
        });
        true
    }

    /// Consuming read from the model cursor: stdout, then one `[stderr]` section, plus the
    /// dropped-output notice when unread bytes exceeded the retained window.
    pub fn read(&self, ctx: &Ctx) -> String {
        let mut s = self.st.lock().unwrap();
        let running = !s.status.terminal();
        let mut lossy = false;
        let mut take = |buf: &Arc<Mutex<Vec<u8>>>, cur: &mut usize| -> String {
            let b = buf.lock().unwrap();
            let mut end = b.len();
            if running {
                end = utf8_boundary(&b, *cur, end);
            }
            let mut start = (*cur).min(end);
            if end - start > RETAIN_BYTES {
                start = end - RETAIN_BYTES;
                while start < end && (b[start] & 0xC0) == 0x80 {
                    start += 1;
                }
                lossy = true;
            }
            *cur = end;
            String::from_utf8_lossy(&b[start..end]).to_string()
        };
        let (mut co, mut ce) = (s.cur_out, s.cur_err);
        let out = take(&self.out, &mut co);
        let err = take(&self.err, &mut ce);
        s.cur_out = co;
        s.cur_err = ce;
        drop(s);
        let sep = if !out.is_empty() && !out.ends_with('\n') { "\n" } else { "" };
        let mut body = out.clone() + &if err.is_empty() { String::new() } else { format!("{}[stderr]\n{}", sep, err) };
        if lossy {
            let mut paths = Vec::new();
            for (name, buf) in [("stdout", &self.out), ("stderr", &self.err)] {
                let b = buf.lock().unwrap();
                if !b.is_empty() {
                    if let Some(p) = ctx.spill(&format!("{}-{}.log", self.id, name), &String::from_utf8_lossy(&b)) {
                        paths.push(p);
                    }
                }
            }
            let notice = format!("[some output was dropped from memory; full output: {}]", if paths.is_empty() { "(unavailable)".to_string() } else { paths.join(", ") });
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&notice);
        }
        body
    }
}

/// Keep a trailing incomplete UTF-8 sequence for the next read while the stream is live.
fn utf8_boundary(b: &[u8], start: usize, end: usize) -> usize {
    let mut i = end;
    let mut back = 0;
    while i > start && back < 4 {
        let c = b[i - 1];
        if c & 0xC0 == 0x80 {
            i -= 1;
            back += 1;
            continue;
        }
        if c >= 0xC0 {
            let need = if c >= 0xF0 { 4 } else if c >= 0xE0 { 3 } else { 2 };
            if back + 1 < need {
                return i - 1;
            }
        }
        break;
    }
    end
}

pub fn status_line(status: Status, detail: Option<&str>) -> String {
    match detail {
        Some(d) => format!("[status: {}, {}]", status.name(), d),
        None => format!("[status: {}]", status.name()),
    }
}

/// The completion notice text the model reads (dsh-tool-jobs fitCompletionNotice, no output cap).
pub fn completion_notice(job: &Job) -> String {
    format!("background job {} ({}: {}) finished {}. Read its output with job_output.", job.id, job.kind, job.label, job.status_line())
}

/// Per-agent job registry plus the pending completion notices.
pub struct Jobs {
    list: Mutex<Vec<Arc<Job>>>,
    /// The owner's inbox: each entry is one user message (its text blocks).
    notices: Mutex<Vec<Vec<String>>>,
    waker: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Default for Jobs {
    fn default() -> Self {
        Jobs { list: Mutex::new(Vec::new()), notices: Mutex::new(Vec::new()), waker: Mutex::new(None) }
    }
}

impl Jobs {
    pub fn set_waker(&self, f: Box<dyn Fn() + Send + Sync>) {
        *self.waker.lock().unwrap() = Some(f);
    }

    pub fn take_notices(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.notices.lock().unwrap())
    }

    /// Queue a message in the owner's inbox (job completion notices, subagent settlements,
    /// send_message deliveries) and wake an idle owner.
    pub fn push_notice(&self, n: &str) {
        self.push_message(vec![n.to_string()]);
    }

    /// Queue a message for the owner's next step without waking it (dsh `agent.inject`).
    pub fn push_quiet(&self, blocks: Vec<String>) {
        self.notices.lock().unwrap().push(blocks);
    }

    /// Queue one user message made of several text blocks.
    pub fn push_message(&self, blocks: Vec<String>) {
        self.notices.lock().unwrap().push(blocks);
        if let Some(w) = &*self.waker.lock().unwrap() {
            w();
        }
    }

    pub fn has_notices(&self) -> bool {
        !self.notices.lock().unwrap().is_empty()
    }

    pub fn get(&self, id: &str) -> Result<Arc<Job>, String> {
        self.list.lock().unwrap().iter().find(|j| j.id == id).cloned().ok_or_else(|| format!("unknown job {}", id))
    }

    pub fn all(&self) -> Vec<Arc<Job>> {
        self.list.lock().unwrap().clone()
    }

    pub fn remove(&self, id: &str) {
        self.list.lock().unwrap().retain(|j| j.id != id);
    }

    /// Admit a job (the limit counts running/stopping jobs).
    pub fn admit(&self, kind: &'static str, label: &str, pgid: i32, out: Arc<Mutex<Vec<u8>>>, err: Arc<Mutex<Vec<u8>>>) -> Result<Arc<Job>, String> {
        let mut l = self.list.lock().unwrap();
        if l.iter().filter(|j| !j.status().terminal()).count() >= MAX_JOBS_PER_OWNER {
            return Err(format!("background job limit reached for this owner (limit: {}); use job_kill to stop an unneeded job, wait for it to finish, then retry", MAX_JOBS_PER_OWNER));
        }
        let id = loop {
            let id = format!("{}-{:016x}", kind, mh_core::util::rand64());
            if !l.iter().any(|j| j.id == id) {
                break id;
            }
        };
        let job = Arc::new(Job {
            id,
            kind,
            label: label.to_string(),
            pgid,
            out,
            err,
            st: Mutex::new(State { status: Status::Running, detail: None, finished_at: None, cur_out: 0, cur_err: 0, waiters: 0, kill_reason: None, kill_requested: false, killed_by_model: false, teardown: false }),
            cv: Condvar::new(),
        });
        l.push(job.clone());
        Ok(job)
    }

    /// Record the terminal outcome, release waiters, and queue a notice when nobody awaited it.
    pub fn settle(&self, job: &Job, o: Outcome) {
        let notify = {
            let mut s = job.st.lock().unwrap();
            if s.status.terminal() {
                return;
            }
            let killed = o.signal.is_some() || s.kill_requested;
            let base = if killed {
                match &o.signal {
                    Some(sig) => format!("signal: {}", sig),
                    None => "killed before exit".to_string(),
                }
            } else {
                format!("exit code: {}", o.code.unwrap_or(0))
            };
            s.status = if killed { Status::Killed } else { Status::Completed };
            s.detail = Some(match (&s.kill_reason, killed) {
                (Some(r), true) => format!("{}; {}", base, r),
                _ => base,
            });
            s.finished_at = Some(mh_core::util::now_ms());
            job.cv.notify_all();
            s.waiters == 0 && !s.killed_by_model && !s.teardown
        };
        if notify {
            self.push_notice(&completion_notice(job));
        }
    }

    /// Cancel every live job without notices (agent teardown).
    pub fn teardown(&self) {
        for j in self.all() {
            j.st.lock().unwrap().teardown = true;
            if j.kill(Some("owner disposed"), false) {
                signal_group(j.pgid, 9);
            }
        }
    }
}

fn job_id(args: &Json) -> Result<&str, String> {
    let id = args.str("job_id").unwrap_or("");
    if id.is_empty() {
        return Err(format!("invalid job_id: expected a non-empty string, got {}", Json::Str(id.to_string()).to_string()));
    }
    Ok(id)
}

pub fn job_output(ctx: &Ctx, args: &Json, abort: &AtomicBool) -> Result<String, String> {
    let id = job_id(args)?;
    let job = ctx.jobs.get(id)?;
    if args.get("wait").and_then(|w| w.as_bool()) == Some(true) {
        let t = args.num("timeout_ms").unwrap_or(WAIT_DEFAULT_MS).min(WAIT_CAP_MS);
        if !t.is_finite() || t <= 0.0 {
            return Err(format!("invalid wait timeout: expected a positive number of milliseconds, got {}", Json::Num(t).to_string()));
        }
        job.wait(Duration::from_millis(t as u64), Some(abort));
        if abort.load(Ordering::Relaxed) {
            return Err("wait aborted".into());
        }
    }
    let text = job.read(ctx);
    let body = if text.is_empty() { "(no new output)".to_string() } else { text };
    Ok(format!("{}{}{}", body, if body.ends_with('\n') { "" } else { "\n" }, job.status_line()))
}

pub fn job_list(ctx: &Ctx) -> Result<String, String> {
    let all = ctx.jobs.all();
    if all.is_empty() {
        return Ok("(no background jobs)".into());
    }
    Ok(all.iter().map(|j| format!("{} [{}] {} — {}", j.id, j.kind, j.status().name(), j.label)).collect::<Vec<_>>().join("\n"))
}

pub fn job_kill(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let id = job_id(args)?;
    let job = ctx.jobs.get(id)?;
    if job.kill(args.str("reason"), true) {
        Ok(format!("requested cancellation of job {}", job.id))
    } else {
        Ok(format!("job {} had already finished {}", job.id, job.status_line()))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn utf8_boundary_holds_back_partial_char() {
        let s = "a好".as_bytes();
        assert_eq!(super::utf8_boundary(s, 0, 3), 1);
        assert_eq!(super::utf8_boundary(s, 0, 4), 4);
    }
}
