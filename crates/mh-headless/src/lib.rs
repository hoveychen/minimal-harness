//! Headless servers over stdin/stdout for any harness that implements
//! [`mh_core::session::Session`]:
//! - [`stdio`]: the long-lived JSON-RPC 2.0 session protocol (`docs/stdio-protocol.md`), what a UI
//!   such as dongle-agent drives as a child process;
//! - [`mcp`]: an MCP server whose tools hand a task to the harness and return its result, so another
//!   agent can use the harness as its subagent.

use mh_core::json::Json;
use mh_core::session::Factory;
use std::sync::Arc;

pub mod mcp;
pub mod stdio;

/// What a binary hands the servers.
pub struct Host {
    /// `{name, version, harness, model}` (the `initialize` answers).
    pub info: Json,
    pub factory: Arc<Factory>,
}

fn p_str(p: &Json, k: &str) -> Option<String> {
    p.str(k).filter(|s| !s.is_empty()).map(|s| s.to_string())
}

#[cfg(test)]
mod tests;
