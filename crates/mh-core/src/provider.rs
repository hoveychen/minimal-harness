//! The boundary between a harness and a provider.
//!
//! A harness owns the system prompt, the tools, the history and the loop; it knows nothing about
//! endpoints, keys or wire formats. A provider owns those and knows nothing about prompts or tools:
//! it serializes whatever [`Req`] it is given, streams [`Ev`]s while the reply arrives, and retries
//! transient failures itself (reporting them as [`Ev::Retry`]).

use crate::msg::{Msg, Reply, ToolDef};
use std::sync::atomic::AtomicBool;

pub struct Req<'a> {
    pub system: &'a str,
    pub messages: &'a [Msg],
    pub tools: &'a [ToolDef],
    pub max_tokens: u64,
    /// Reasoning effort: "off" | "low" | "high" | "max" (the provider maps it to its protocol).
    pub effort: &'a str,
    /// The harness's conversation id (providers may forward it, e.g. as a request header).
    pub session: &'a str,
    /// What the request is for: providers may tag requests (dsh's compaction header).
    pub purpose: Purpose,
    pub abort: &'a AtomicBool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Purpose {
    /// A main agent-loop step.
    Step,
    /// A context-compaction summarization request.
    Compaction,
    /// An auxiliary request (titles and the like): no tools.
    Aux,
}

pub enum Ev<'a> {
    Text(&'a str),
    Reasoning(&'a str),
    ToolStart { id: &'a str, name: &'a str },
    ToolArgs(&'a str),
    /// The attempt failed; everything streamed so far for this step is void and the same request
    /// goes out again after `delay_ms` (retry `attempt` of `max`).
    Retry { attempt: u32, max: u32, delay_ms: u64, reason: &'a str },
}

/// One web-search source (a provider's server-side search tool).
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub url: String,
    pub title: Option<String>,
    pub snippet: Option<String>,
    pub published: Option<String>,
}

/// The result of one web-search query (dsh-web `SearchResult`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SearchResult {
    pub content: Option<String>,
    pub sources: Vec<Source>,
    pub truncated: bool,
}

pub trait Provider: Send + Sync {
    /// The model id requests go to (harnesses may mention it in their system prompt).
    fn model(&self) -> &str;
    /// Stream one request; `on` sees events as they arrive.
    fn stream(&self, r: &Req, on: &mut dyn FnMut(Ev)) -> Result<Reply, String>;
    /// Server-side web search for one query, when the provider has one.
    /// Errors are model-facing text (the tool reports them as they are).
    fn web_search(&self, _query: &str) -> Result<SearchResult, String> {
        Err("no usable web provider is registered".into())
    }
}
