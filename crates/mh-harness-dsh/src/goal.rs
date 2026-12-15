//! Session goals, mirroring dsh 0.2.1-rc.2 (dsh-goal, dsh-tool-goal, dsh-goal-round-driver,
//! dsh-command-goal) with dsh-base's defaults: maxGoalRounds 256, blocked after 3 rounds.
//! - `create_goal` / `update_goal` edit|pause|resume need a direct human turn on a top-level
//!   agent; `complete` / `blocked` are also allowed in the goal's current automatic round, where
//!   they queue dsh's `<goal_complete>` / `<goal_blocked>` wrap-up for the next step;
//! - while the goal is active and armed, an idle agent (with no children running) starts the
//!   next round with dsh's `<goal_round>` user message; the round limit blocks it silently;
//! - activation (armed/disarmed) is runtime only: errors, max-tokens endings and stops outside a
//!   round disarm; a stopped round pauses the goal (only a human can resume a paused goal).

use mh_core::json::Json;

pub const DEFAULT_MAX_ROUNDS: u64 = 256;
pub const BLOCKED_AFTER: u64 = 3;

#[derive(Clone, Debug, PartialEq)]
pub struct Goal {
    pub id: String,
    pub revision: u64,
    pub objective: String,
    /// active | paused | blocked | complete
    pub phase: &'static str,
    pub rounds_started: u64,
    pub max_rounds: u64,
    pub blocked: Option<(String, String)>,
    pub armed: bool,
}

/// Who opened the current turn (dsh: user-sourced message in the open turn, or the goal round).
#[derive(Clone, Debug, PartialEq)]
pub enum Auth {
    Human,
    Round { id: String, revision: u64, round: u64 },
    None,
}

pub struct State {
    pub goal: Option<Goal>,
    pub auth: Auth,
    pub root: bool,
}

impl Default for State {
    fn default() -> Self {
        State { goal: None, auth: Auth::None, root: true }
    }
}

fn uuid() -> String {
    let (a, b) = (crate::agent::rand64(), crate::agent::rand64());
    format!("{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xffff, a & 0xfff, 0x8000 | ((b >> 48) & 0x3fff), b & 0xffff_ffff_ffff)
}

/// dsh `goalValue` + `JSON.stringify`.
pub fn value(g: Option<&Goal>) -> String {
    match g {
        None => "{\"goal\":null}".into(),
        Some(g) => {
            let mut o = Json::obj().with("id", g.id.as_str()).with("revision", g.revision).with("objective", g.objective.as_str()).with("phase", g.phase).with("roundsStarted", g.rounds_started).with("maxGoalRounds", g.max_rounds);
            if let Some((c, m)) = &g.blocked {
                o.set("blockedReason", Json::obj().with("code", c.as_str()).with("message", m.as_str()));
            }
            Json::obj().with("goal", o).with("activation", if g.armed { "armed" } else { "disarmed" }).to_string()
        }
    }
}

/// dsh `renderGoalRoundPrompt`.
pub fn round_prompt(g: &Goal, round: u64) -> String {
    format!(
        "<goal_round>\nObjective: {}\nRound: {}/{}\n\nContinue working toward the objective in this same session. Treat the current workspace, tool results, and durable session state as authoritative; inspect them instead of assuming earlier narration is still current. Make concrete progress and verify the result. Before claiming completion, gather evidence that the whole objective is achieved, read the current goal, and mark it complete. If work remains, leave the goal active for the next round. Follow the configured goal-tool policy before reporting a blocker.\n</goal_round>",
        Json::Str(g.objective.clone()).to_string(),
        round,
        g.max_rounds
    )
}

/// dsh `renderWrapupContext`.
pub fn wrapup(objective: &str, blocked: Option<&str>) -> String {
    let heading = format!("Objective: {}\n", Json::Str(objective.to_string()).to_string());
    match blocked {
        None => format!("<goal_complete>\n{}The goal is marked complete and this autonomous run is ending. Write the closing message to the user now: state the outcome, summarize what was done and how it was verified, and point to the concrete results (files, commits, or other artifacts). Report only what earlier rounds and tool results in this session actually establish; when a detail is not in the session, say so instead of inventing it. Note anything the user should review or do next. Address the user directly. Do not call any more tools in this run; further work waits for the user's next instruction.\n</goal_complete>", heading),
        Some(r) => format!("<goal_blocked>\n{}Blocked: {}\nThe goal is marked blocked and this autonomous run is ending. Write the closing message to the user now: state what has been completed so far, describe the concrete blocking condition and what you tried, and say exactly what you need from the user to continue. Report only what earlier rounds and tool results in this session actually establish; when a detail is not in the session, say so instead of inventing it. Address the user directly. Do not call any more tools in this run; further work waits for the user's next instruction.\n</goal_blocked>", heading, Json::Str(r.to_string()).to_string()),
    }
}

fn direct_human(st: &State) -> bool {
    st.root && st.auth == Auth::Human
}

fn require_human(st: &State) -> Result<(), String> {
    if direct_human(st) {
        Ok(())
    } else {
        Err("this goal operation requires a direct human turn on a top-level agent".into())
    }
}

fn round_cap(v: f64) -> Result<u64, String> {
    if v.fract() != 0.0 || v < 1.0 || v > 9007199254740991.0 {
        return Err("maxGoalRounds must be a positive safe integer".into());
    }
    Ok(v as u64)
}

fn transition(g: &Goal, op: &str, allowed: &[&str]) -> String {
    format!("cannot {} goal \"{}\" from phase \"{}\"; expected {}", op, g.id, g.phase, allowed.join(" or "))
}

impl State {
    pub fn get(&self) -> String {
        value(self.goal.as_ref())
    }

    /// Host-side create (`/goal <objective>`) or the tool after its authority check.
    pub fn create(&mut self, objective: &str, max: Option<f64>) -> Result<&Goal, String> {
        let objective = objective.trim();
        if objective.is_empty() {
            return Err("goal objective must be a non-empty string".into());
        }
        let max = match max {
            Some(m) => round_cap(m)?,
            None => DEFAULT_MAX_ROUNDS,
        };
        if let Some(g) = &self.goal {
            if g.phase != "complete" {
                return Err(format!("goal \"{}\" already exists with phase \"{}\"", g.id, g.phase));
            }
        }
        self.goal = Some(Goal { id: format!("goal-{}", uuid()), revision: 1, objective: objective.to_string(), phase: "active", rounds_started: 0, max_rounds: max, blocked: None, armed: true });
        Ok(self.goal.as_ref().unwrap())
    }

    fn expect(&mut self, id: &str, revision: u64) -> Result<&mut Goal, String> {
        let g = self.goal.as_mut().ok_or("no current goal")?;
        if g.id != id || g.revision != revision {
            return Err(format!("stale goal ref \"{}\" revision {}; current is \"{}\" revision {}", id, revision, g.id, g.revision));
        }
        Ok(g)
    }

    pub fn pause(&mut self, id: &str, revision: u64) -> Result<(), String> {
        let g = self.expect(id, revision)?;
        if g.phase != "active" {
            return Err(transition(g, "pause", &["active"]));
        }
        g.phase = "paused";
        g.revision += 1;
        g.armed = false;
        Ok(())
    }

    pub fn resume(&mut self, id: &str, revision: u64) -> Result<(), String> {
        let g = self.expect(id, revision)?;
        if !["active", "paused", "blocked"].contains(&g.phase) {
            return Err(transition(g, "resume", &["active", "paused", "blocked"]));
        }
        if g.phase == "active" && g.armed {
            return Err(format!("goal \"{}\" is already active and armed", g.id));
        }
        if g.rounds_started >= g.max_rounds {
            return Err(format!("goal \"{}\" exhausted {} goal rounds; increase maxGoalRounds before resuming", g.id, g.max_rounds));
        }
        g.phase = "active";
        g.blocked = None;
        g.revision += 1;
        g.armed = true;
        Ok(())
    }

    fn complete(&mut self, id: &str, revision: u64) -> Result<(), String> {
        let g = self.expect(id, revision)?;
        if !["active", "paused", "blocked"].contains(&g.phase) {
            return Err(transition(g, "complete", &["active", "paused", "blocked"]));
        }
        g.phase = "complete";
        g.blocked = None;
        g.revision += 1;
        g.armed = false;
        Ok(())
    }

    pub fn block(&mut self, id: &str, revision: u64, code: &str, message: &str) -> Result<(), String> {
        let g = self.expect(id, revision)?;
        if g.phase != "active" {
            return Err(transition(g, "block", &["active"]));
        }
        g.phase = "blocked";
        g.blocked = Some((code.to_string(), message.trim().to_string()));
        g.revision += 1;
        g.armed = false;
        Ok(())
    }

    pub fn clear(&mut self) {
        self.goal = None;
    }

    pub fn disarm(&mut self) {
        if let Some(g) = self.goal.as_mut() {
            g.armed = false;
        }
    }

    /// Ready for an automatic round?
    pub fn drivable(&self) -> bool {
        self.goal.as_ref().map(|g| g.phase == "active" && g.armed).unwrap_or(false)
    }

    /// Admit the next round (dsh drive): the round's prompt, or None (round limit -> blocked).
    pub fn next_round(&mut self) -> Option<String> {
        if !self.drivable() {
            return None;
        }
        let g = self.goal.clone().unwrap();
        if g.rounds_started >= g.max_rounds {
            let _ = self.block(&g.id, g.revision, "round-limit", &format!("Goal reached its configured limit of {} rounds.", g.max_rounds));
            return None;
        }
        let round = g.rounds_started + 1;
        let prompt = round_prompt(&g, round);
        self.goal.as_mut().unwrap().rounds_started = round;
        self.auth = Auth::Round { id: g.id.clone(), revision: g.revision, round };
        Some(prompt)
    }

    /// A round ended by a stop: dsh pauses the goal (a human resumes it).
    pub fn round_stopped(&mut self) {
        if let (Auth::Round { id, revision, .. }, Some(g)) = (&self.auth, &self.goal) {
            if &g.id == id && g.revision == *revision && g.phase == "active" && g.armed {
                let (id, rev) = (g.id.clone(), g.revision);
                let _ = self.pause(&id, rev);
            }
        }
    }
}

/// `get_goal` / `create_goal` / `update_goal`. Returns (result, wrap-up message to queue).
pub fn tool(st: &mut State, name: &str, args: &Json) -> Result<(String, Option<String>), String> {
    match name {
        "get_goal" => Ok((st.get(), None)),
        "create_goal" => {
            require_human(st)?;
            st.create(args.str("objective").unwrap_or(""), args.num("max_goal_rounds"))?;
            Ok((st.get(), None))
        }
        _ => update(st, args),
    }
}

fn update(st: &mut State, args: &Json) -> Result<(String, Option<String>), String> {
    let id = args.str("goal_id").unwrap_or("");
    let rev = args.num("revision").unwrap_or(0.0);
    if id.is_empty() || id != id.trim() || rev.fract() != 0.0 || rev < 1.0 || rev > 9007199254740991.0 {
        return Err("goal_id must be non-empty and revision must be a positive safe integer".into());
    }
    let rev = rev as u64;
    let action = args.str("action").unwrap_or("");
    let has_text = |k: &str| args.str(k).map(|s| !s.is_empty()).unwrap_or(false);
    let has_cap = args.num("max_goal_rounds").map(|n| n != 0.0).unwrap_or(false);
    match action {
        "edit" => {
            require_human(st)?;
            if has_text("blocked_reason") {
                return Err("blocked_reason is valid only with action blocked".into());
            }
            let objective = if has_text("objective") { args.str("objective") } else { None };
            let cap = if has_cap { args.num("max_goal_rounds") } else { None };
            st.expect(id, rev)?;
            if objective.is_none() && cap.is_none() {
                return Err("goal edit requires objective and/or maxGoalRounds".into());
            }
            let objective = match objective {
                Some(o) if o.trim().is_empty() => return Err("goal objective must be a non-empty string".into()),
                o => o.map(|o| o.trim().to_string()),
            };
            let cap = cap.map(round_cap).transpose()?;
            let g = st.goal.as_mut().unwrap();
            if let Some(o) = objective {
                g.objective = o;
            }
            if let Some(c) = cap {
                g.max_rounds = c;
            }
            g.revision += 1;
            Ok((st.get(), None))
        }
        "pause" | "resume" => {
            require_human(st)?;
            if has_text("objective") || has_cap || has_text("blocked_reason") {
                return Err("objective and max_goal_rounds are valid only with action edit; blocked_reason is valid only with action blocked".into());
            }
            if action == "resume" {
                if let Some(g) = &st.goal {
                    if g.id == id && g.revision == rev && g.phase == "paused" {
                        return Err("the model cannot resume a paused goal; the user must resume it".into());
                    }
                }
                st.resume(id, rev)?;
            } else {
                st.pause(id, rev)?;
            }
            Ok((st.get(), None))
        }
        _ => {
            // complete | blocked
            let round = if direct_human(st) {
                None
            } else {
                match (&st.auth, &st.goal) {
                    (Auth::Round { id: gid, revision, round }, Some(g)) if &g.id == gid && g.revision == *revision && g.rounds_started == *round => Some(g.rounds_started),
                    _ => return Err("complete and blocked require a direct human turn or the current goal round".into()),
                }
            };
            if has_text("objective") || has_cap {
                return Err("objective and max_goal_rounds are valid only with action edit".into());
            }
            let reason = args.str("blocked_reason");
            if action == "complete" && has_text("blocked_reason") {
                return Err("blocked_reason is valid only with action blocked".into());
            }
            if action == "blocked" && reason.map(|r| r.trim().is_empty()).unwrap_or(true) {
                return Err("blocked_reason is required with action blocked".into());
            }
            if let (Some(n), "blocked") = (round, action) {
                if n < BLOCKED_AFTER {
                    return Err(format!("blocked requires at least {} consecutive goal rounds; current round is {}", BLOCKED_AFTER, n));
                }
            }
            if action == "complete" {
                st.complete(id, rev)?;
            } else {
                st.block(id, rev, "model-reported", reason.unwrap_or(""))?;
            }
            let objective = st.goal.as_ref().map(|g| g.objective.clone()).unwrap_or_default();
            let wrap = round.map(|_| wrapup(&objective, if action == "blocked" { reason } else { None }));
            Ok((st.get(), wrap))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_authority_and_wrapup() {
        let mut st = State::default();
        st.auth = Auth::Human;
        let (r, _) = tool(&mut st, "create_goal", &Json::obj().with("objective", "Count to three, one number per round.").with("max_goal_rounds", 5u64)).unwrap();
        let id = st.goal.as_ref().unwrap().id.clone();
        assert_eq!(r, format!("{{\"goal\":{{\"id\":\"{}\",\"revision\":1,\"objective\":\"Count to three, one number per round.\",\"phase\":\"active\",\"roundsStarted\":0,\"maxGoalRounds\":5}},\"activation\":\"armed\"}}", id));
        assert!(id.starts_with("goal-") && id.len() == 41);
        let p = st.next_round().unwrap();
        assert!(p.starts_with("<goal_round>\nObjective: \"Count to three, one number per round.\"\nRound: 1/5\n\nContinue working"));
        let e = tool(&mut st, "update_goal", &Json::obj().with("goal_id", "nope").with("revision", 1u64).with("action", "pause")).unwrap_err();
        assert_eq!(e, "this goal operation requires a direct human turn on a top-level agent");
        let e = tool(&mut st, "update_goal", &Json::obj().with("goal_id", id.as_str()).with("revision", 1u64).with("action", "blocked").with("blocked_reason", "x")).unwrap_err();
        assert_eq!(e, "blocked requires at least 3 consecutive goal rounds; current round is 1");
        let (r, wrap) = tool(&mut st, "update_goal", &Json::obj().with("goal_id", id.as_str()).with("revision", 1u64).with("action", "complete")).unwrap();
        assert!(r.contains("\"revision\":2") && r.contains("\"phase\":\"complete\"") && r.ends_with("\"activation\":\"disarmed\"}"));
        assert!(wrap.unwrap().starts_with("<goal_complete>\nObjective: \"Count to three, one number per round.\"\nThe goal is marked complete"));
        assert!(st.next_round().is_none());
        assert_eq!(value(None), "{\"goal\":null}");
    }

    #[test]
    fn round_limit_blocks_silently() {
        let mut st = State::default();
        st.create("x", Some(1.0)).unwrap();
        assert!(st.next_round().is_some());
        assert!(st.next_round().is_none());
        let g = st.goal.as_ref().unwrap();
        assert_eq!(g.phase, "blocked");
        assert_eq!(g.blocked, Some(("round-limit".into(), "Goal reached its configured limit of 1 rounds.".into())));
    }
}
