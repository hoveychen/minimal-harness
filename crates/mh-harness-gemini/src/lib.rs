//! gemini-cli-like harness: google-gemini/gemini-cli's non-interactive agent loop,
//! system prompt, session context, tool declarations and tool outputs, on Gemini models.
//!
//! Reproduced from gemini-cli @ a637190 (v0.75.0-nightly.20261208, Apache-2.0). The system prompt and
//! tool declarations in `upstream/` are gemini-cli's own output, captured from a real run (YOLO,
//! non-interactive, the trimmed tool set below) — see `UPSTREAM.md` for what differs and why.
//!
//! Tool set (gemini-cli names): `list_directory`, `read_file`, `grep_search`, `glob`, `replace`,
//! `write_file`, `run_shell_command`.

pub mod agent;
pub mod compress;
pub mod context;
pub mod edit;
pub mod grep;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod prompt;
pub mod shell;
pub mod tools;

pub use agent::{Agent, Config};
