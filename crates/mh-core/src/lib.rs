//! minimal-harness core. Everything a harness and a provider share and nothing either one owns:
//!
//! - [`msg`]: the conversation model (messages, blocks, tool definitions, usage);
//! - [`provider`]: the [`provider::Provider`] trait — a harness hands it a system prompt, tools and
//!   messages and gets streamed events and a reply back; endpoints, keys and wire protocols stay inside;
//! - [`event`]: the headless event stream (JSONL in `exec`, JSON-RPC notifications in `stdio`);
//! - [`json`], [`http`]: dependency-free JSON and HTTP/1.1 (TLS behind the `tls` feature);
//! - [`util`]: ids, time, sha256, base64.

pub mod event;
pub mod history;
pub mod http;
pub mod json;
pub mod msg;
pub mod provider;
pub mod rpc;
pub mod session;
pub mod util;

pub use json::Json;
