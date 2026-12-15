//! A long-lived headless session: what the `stdio` protocol and the MCP server drive, whatever
//! the harness. A harness implements [`Session`]; its events reach the host through the sink it
//! was created with, already in the public form of [`crate::event`] (the same objects `exec`
//! prints), plus the session-level events:
//!
//! | `type` | fields |
//! |---|---|
//! | `turn.started` | `turn`, `reason` (`user` / `wake`: inbox notices / `goal`) |
//! | `turn.completed` | `turn`, `usage`, `settled` (nothing else will start on its own: no subagent running, no notice pending, no goal round due) |
//! | `turn.failed` | `turn`, `error: {message}`, `settled` |
//! | `state` | `state` (as [`Session::state`]) |
//! | `title` | `title` |
//!
//! A "turn" here is one busy period: a user message, or a run the session opened by itself
//! (a subagent's or a background job's completion notice, a goal round).

use crate::json::Json;
use std::sync::Arc;

pub type Sink = Arc<dyn Fn(Json) + Send + Sync>;

/// Error codes of the session methods (JSON-RPC application range).
pub const BUSY: i64 = -32001;
pub const NO_SESSION: i64 = -32002;
pub const NOT_FOUND: i64 = -32003;
pub const REJECTED: i64 = -32004;
pub const UNSUPPORTED: i64 = -32005;

pub type Res<T> = Result<T, (i64, String)>;

pub fn unsupported<T>(what: &str) -> Res<T> {
    Err((UNSUPPORTED, format!("{} is not supported by this harness", what)))
}

/// How a session starts.
#[derive(Clone, Default)]
pub struct Start {
    pub workdir: Option<String>,
    pub effort: Option<String>,
    /// Resume: a conversation exported by [`Session::history`] (its `history` field), and the
    /// session id and current directory it had.
    pub history: Option<Json>,
    pub id: Option<String>,
    pub cwd: Option<String>,
    /// A human answers plan reviews (`plan/review`); without one `exit_plan_mode` is refused, as
    /// in `exec`.
    pub interactive: bool,
    /// Generate a title after the first request (`title` event).
    pub title: bool,
    /// Start in plan mode.
    pub plan: bool,
}

pub trait Session: Send + Sync {
    fn id(&self) -> String;
    /// `{session_id, harness, model, workdir, effort}`.
    fn info(&self) -> Json;
    /// Start a turn on the typed text and attachments (see `docs/stdio-protocol.md`: `{type:
    /// "image", ...}` as normalized by the client, `{type: "file", name, data | path}`); returns
    /// the turn number at once, the turn runs on its own thread. `BUSY` while one runs.
    fn start_turn(&self, text: &str, attachments: &[Json], effort: Option<String>) -> Res<u64>;
    /// Stop the running turn (dongle's Stop).
    fn interrupt(&self);
    fn busy(&self) -> bool;
    /// Everything a UI shows beside the transcript: `{busy, plan, review, goal, agents, mcp_errors, usage}`.
    fn state(&self) -> Json;
    /// `{session_id, workdir, cwd, history}`; `BUSY` during a turn.
    fn history(&self) -> Res<Json>;
    /// Stop everything the session runs (subagents, background jobs).
    fn close(&self);

    fn set_plan(&self, _active: bool) -> Res<String> {
        unsupported("plan mode")
    }
    /// `decision`: approve | keep | dismiss.
    fn plan_review(&self, _decision: &str, _feedback: &str) -> Res<bool> {
        unsupported("plan review")
    }
    /// `action`: create | pause | resume | clear.
    fn goal(&self, _action: &str, _objective: &str) -> Res<Json> {
        unsupported("goals")
    }
    fn interrupt_agent(&self, _agent: &str) -> Res<()> {
        unsupported("subagents")
    }
    /// Answer an open `question` event (`id`), `answers`: one array of chosen option strings per
    /// question, in order. `Ok(false)` when no such question is open.
    fn answer(&self, _id: &str, _answers: &Json) -> Res<bool> {
        unsupported("questions")
    }
}

/// Makes sessions; `sink` receives the new session's events.
pub type Factory = dyn Fn(Start, Sink) -> Result<Arc<dyn Session>, String> + Send + Sync;
