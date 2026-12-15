//! codex-like harness: openai/codex (rust-v0.177.4, commit 50c90d2e, Apache-2.0) in code mode
//! (gpt-6.3-astra, codex's default): the `additional_tools` item with `exec` (JavaScript on an
//! embedded QuickJS, nested tools unified exec, `apply_patch`, `view_image`, clock, MCP
//! resources, the user's MCP servers as deferred `mcp__<server>` namespaces), `wait` and `send_message_to_user_async`; base instructions, permissions +
//! environment context, the sampling loop and inline compaction, on the Responses API. See
//! `UPSTREAM.md`.

pub mod agent;
pub mod apply_patch;
pub mod code_mode;
pub mod exec;
pub mod ids;
pub mod mcp;
pub mod prompt;
pub mod session;
pub mod tools;
pub mod wire;

pub use agent::{Agent, Config};
