//! codex-like harness: openai/codex (rust-v0.177.4, commit 50c90d2e, Apache-2.0) classic tool path
//! (gpt-5.5 / unknown models): base instructions, permissions + environment context, unified exec
//! (`exec_command` / `write_stdin`), freeform `apply_patch`, `view_image`, optional `update_plan`,
//! the sampling loop and inline compaction, on the Responses API. See `UPSTREAM.md`.

pub mod agent;
pub mod apply_patch;
pub mod exec;
pub mod ids;
pub mod prompt;
pub mod session;
pub mod tools;
pub mod wire;

pub use agent::{Agent, Config};
