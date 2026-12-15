//! Plan mode, mirroring dsh 0.2.1-rc.2 (dsh-plan-mode with dsh-base's section text):
//! - only the human enters or leaves (`/plan [message]`, `/plan off`); while active the system
//!   prompt gains the plan-policy section (order 500). Tools are not restricted;
//! - a switch between turns commits at once and queues dsh's narration (only when the last request
//!   header described the other mode); a switch during a turn applies at the next step;
//! - `exit_plan_mode` asks the user to review the plan: approve leaves plan mode from the next step,
//!   keep planning returns the feedback as a tool error, dismiss ends the turn.
//! The changed system prompt reaches the model as an in-history system message (agent.rs).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub const POLICY: &str = include_str!("../assets/plan_policy.txt");

#[derive(Default)]
pub struct State {
    /// The committed mode (dsh `plan/mode` events).
    pub logged: bool,
    /// A selection waiting for the next step: (active, narrate).
    pub pending: Option<(bool, bool)>,
    /// The mode recorded with the last request header (None before the first request).
    pub told: Option<bool>,
}

pub enum Answer {
    Approve,
    Keep(String),
    Dismiss,
}

#[derive(Default)]
pub struct Plan {
    pub st: Mutex<State>,
    /// The plan under review and its answer.
    review: Mutex<Option<(String, Option<Answer>)>>,
    cv: Condvar,
    /// A human can answer reviews (the web UI); `run` mode has none.
    pub answerer: AtomicBool,
    /// Set by a dismissed review: end the turn after the current tool batch.
    pub conclude: AtomicBool,
}

pub const NARRATE_ON: &str = "The user switched this session to plan mode.";
pub const NARRATE_OFF: &str = "The user switched this session back to the default mode.";

impl Plan {
    /// Mode in effect for the next step's system prompt.
    pub fn effective(&self) -> bool {
        let s = self.st.lock().unwrap();
        s.pending.map(|p| p.0).unwrap_or(s.logged)
    }

    pub fn active(&self) -> bool {
        self.st.lock().unwrap().logged
    }

    fn narration(s: &State, target: bool) -> Option<&'static str> {
        match s.told {
            Some(t) if t != target => Some(if target { NARRATE_ON } else { NARRATE_OFF }),
            _ => None,
        }
    }

    /// dsh `planMode.set`. `in_turn`: the agent is running a turn. Returns the narration to queue
    /// in the inbox (between turns only) and the UI text.
    pub fn set(&self, active: bool, in_turn: bool) -> (Option<&'static str>, &'static str) {
        let mut s = self.st.lock().unwrap();
        let cur = s.pending.map(|p| p.0).unwrap_or(s.logged);
        if active == cur {
            return (None, if active { "计划模式已开启" } else { "计划模式已关闭" });
        }
        if in_turn {
            s.pending = Some((active, true));
            return (None, if active { "下一步起进入计划模式" } else { "下一步起退出计划模式" });
        }
        s.pending = None;
        s.logged = active;
        (Self::narration(&s, active), if active { "计划模式已开启" } else { "计划模式已关闭" })
    }

    /// At an accepted step: commit a pending selection; returns its narration (appended at the
    /// end of the step's messages).
    pub fn on_step(&self) -> Option<&'static str> {
        let mut s = self.st.lock().unwrap();
        let (target, narrate) = s.pending.take()?;
        if target == s.logged {
            return None;
        }
        let n = if narrate { Self::narration(&s, target) } else { None };
        s.logged = target;
        n
    }

    /// A request header was written (first request, new series, config change).
    pub fn header(&self) {
        let mut s = self.st.lock().unwrap();
        s.told = Some(s.logged);
    }

    pub fn reviewing(&self) -> Option<String> {
        self.review.lock().unwrap().as_ref().filter(|r| r.1.is_none()).map(|r| r.0.clone())
    }

    /// The human's answer to the open review.
    pub fn answer(&self, a: Answer) -> bool {
        let mut r = self.review.lock().unwrap();
        match r.as_mut() {
            Some(x) if x.1.is_none() => {
                x.1 = Some(a);
                self.cv.notify_all();
                true
            }
            _ => false,
        }
    }

    /// `exit_plan_mode`. `child`: the caller is a delegated agent; `on_open` announces the review.
    pub fn exit_tool(&self, plan: &str, child: bool, abort: &AtomicBool, on_open: &mut dyn FnMut(&str)) -> Result<String, String> {
        if !self.active() {
            return Err("exit_plan_mode is only available in plan mode".into());
        }
        let t = plan.trim();
        let ok = t.strip_prefix('#').map(|r| r.starts_with(char::is_whitespace) && r.trim_start().chars().next().map(|c| !c.is_whitespace()).unwrap_or(false)).unwrap_or(false);
        if !ok {
            return Err("exit_plan_mode requires a non-empty markdown plan starting with a # heading".into());
        }
        if child {
            return Err("human interaction is unavailable while the calling agent is owned by another live agent; include the unresolved question or decision in the child agent's final result".into());
        }
        if !self.answerer.load(Ordering::SeqCst) {
            return Err("no user-questions answerer accepted the request".into());
        }
        *self.review.lock().unwrap() = Some((plan.to_string(), None));
        on_open(plan);
        let mut r = self.review.lock().unwrap();
        let answer = loop {
            if let Some((_, a)) = r.as_mut() {
                if let Some(a) = a.take() {
                    break Some(a);
                }
            }
            if abort.load(Ordering::Relaxed) {
                break None;
            }
            r = self.cv.wait_timeout(r, Duration::from_millis(100)).unwrap().0;
        };
        *r = None;
        drop(r);
        match answer {
            None => Err("tool call aborted".into()),
            Some(Answer::Approve) => {
                self.st.lock().unwrap().pending = Some((false, false));
                Ok("Plan approved — plan mode exited; carry out the plan starting with your next step.".into())
            }
            Some(Answer::Keep(f)) if f.is_empty() => Err("The user chose to keep planning; revise the plan and present it again.".into()),
            Some(Answer::Keep(f)) => Err(format!("The user chose to keep planning; their feedback: {}", f)),
            Some(Answer::Dismiss) => {
                self.conclude.store(true, Ordering::SeqCst);
                Ok("The user dismissed the plan review to reply in their own words; plan mode remains active.".into())
            }
        }
    }
}
