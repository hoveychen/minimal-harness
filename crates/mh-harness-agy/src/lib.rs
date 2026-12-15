//! agy-like harness: what Antigravity CLI 1.5.12 (`agy`) sends to Gemini — its system prompt,
//! tools (PascalCase arguments), message wrapping (`<USER_REQUEST>`, `<SYSTEM_MESSAGE>`, tool
//! outputs stamped `Created At` / `Completed At`) and checkpoint compaction — on the public Gemini
//! API (`mh-provider-gemini`, API key). See `UPSTREAM.md` for the sources, the cuts and what is
//! inferred.
//!
//! - [`prompt`]: the upstream texts and their rendering;
//! - [`wire`]: agy's request body (via the provider's `body_hook`);
//! - [`tools`]: tool dispatch and the file tools; [`task`]: `run_command` / `manage_task`;
//!   [`sub`]: subagents and messaging;
//! - [`agent`]: the loop; [`session`]: the long-lived headless session.

pub mod agent;
pub mod prompt;
pub mod session;
pub mod sub;
pub mod task;
pub mod tools;
pub mod wire;

use mh_core::json::Json;
use mh_core::provider::Provider;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const HARNESS: &str = "agy";
pub const EFFORTS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// agy experiment `claude-1m_840k`: compact once a request's prompt passes this many tokens.
pub const DEFAULT_COMPACT_AT: u64 = 840_000;

/// What every agent of a session shares.
#[derive(Clone)]
pub struct Cfg {
    pub llm: Arc<dyn Provider>,
    /// `invoke_subagent` `Model` aliases (`flash_lite`, `flash`, `pro`); a missing one inherits.
    pub models: Vec<(String, Arc<dyn Provider>)>,
    pub workdir: PathBuf,
    pub app_data_dir: PathBuf,
    pub skills: Vec<prompt::Skill>,
    pub mcp: Arc<mh_mcp::Servers>,
    pub compact_at: u64,
    pub effort: String,
}

impl Cfg {
    pub fn new(llm: Arc<dyn Provider>, workdir: PathBuf, app_data_dir: PathBuf) -> Cfg {
        Cfg { llm, models: Vec::new(), workdir, app_data_dir, skills: Vec::new(), mcp: mh_mcp::Servers::none(), compact_at: DEFAULT_COMPACT_AT, effort: "medium".into() }
    }

    /// The MCP servers as the prompt lists them (every tool lazy).
    pub fn mcp_listing(&self) -> Vec<(String, Vec<String>)> {
        self.mcp.list.iter().map(|m| (m.name.clone(), m.tools.iter().map(|t| t.raw.clone()).collect())).collect()
    }

    /// agy writes each MCP tool's schema to `<appDataDir>/mcp/<server>/<tool>.json` (and the
    /// server's instructions to `instructions.md`) for the model to read before `call_mcp_tool`.
    pub fn write_mcp_schemas(&self) {
        for m in &self.mcp.list {
            let dir = self.app_data_dir.join("mcp").join(&m.name);
            if std::fs::create_dir_all(&dir).is_err() {
                continue;
            }
            for (t, d) in m.tools.iter().zip(m.defs()) {
                let j = Json::obj().with("name", t.raw.as_str()).with("description", d.description.as_str()).with("inputSchema", d.schema);
                let _ = std::fs::write(dir.join(format!("{}.json", t.raw)), j.to_string());
            }
            if !m.instructions.is_empty() {
                let body = m.instructions.splitn(2, "\n\n").nth(1).unwrap_or(&m.instructions);
                let _ = std::fs::write(dir.join("instructions.md"), body);
            }
        }
    }
}

type Waker = Arc<dyn Fn() + Send + Sync>;

/// An agent's inbox: rendered `<SYSTEM_MESSAGE>` user contents, claimed before its next step;
/// a push wakes an idle owner.
#[derive(Default)]
pub struct Inbox {
    msgs: Mutex<Vec<String>>,
    waker: Mutex<Option<Waker>>,
}

impl Inbox {
    pub fn new() -> Arc<Inbox> {
        Arc::new(Inbox::default())
    }
    pub fn set_waker(&self, w: Waker) {
        *self.waker.lock().unwrap() = Some(w);
    }
    pub fn push(&self, msg: String) {
        self.msgs.lock().unwrap().push(msg);
        let w = self.waker.lock().unwrap().clone();
        if let Some(w) = w {
            w();
        }
    }
    /// A message from `sender` stamped now.
    pub fn message(&self, sender: &str, priority: &str, content: &str) {
        self.push(prompt::system_message(sender, priority, content, &prompt::utc_now()));
    }
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.msgs.lock().unwrap())
    }
    pub fn is_empty(&self) -> bool {
        self.msgs.lock().unwrap().is_empty()
    }
}

/// A new conversation id (UUID v4 form, as agy's).
pub fn new_id() -> String {
    let a = mh_core::util::rand64();
    let b = mh_core::util::rand64() ^ a.rotate_left(17);
    let h = format!("{:016x}{:016x}", a, b);
    format!("{}-{}-4{}-{}{}-{}", &h[0..8], &h[8..12], &h[13..16], ["8", "9", "a", "b"][(b as usize) % 4], &h[17..20], &h[20..32])
}
