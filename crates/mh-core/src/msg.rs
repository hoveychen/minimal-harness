//! The conversation model shared by harnesses and providers. A harness builds `Msg`s; a provider
//! serializes them in its wire protocol and parses replies back into `Block`s.

use crate::json::Json;

#[derive(Clone, Debug)]
pub enum Block {
    Text(String),
    Reasoning { text: String, sig: Option<String> },
    ToolCall { id: String, name: String, args: String },
}

/// An image (base64).
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub media_type: String,
    pub data: String,
}

/// One block of a user turn with attachments, or of a tool result with images.
#[derive(Clone, Debug)]
pub enum Part {
    Text(String),
    Image(Image),
}

#[derive(Clone, Debug)]
pub enum Msg {
    /// One user turn; each string is one text block (prompt, runtime context, ...).
    User(Vec<String>),
    /// A user turn with attachments: dsh's order, attachments first (an image is its handle text and
    /// then the image), the typed text last.
    UserParts(Vec<Part>),
    Assistant(Vec<Block>),
    /// A tool result. `parts` empty: the result is the text `content`. Otherwise `parts` is the
    /// model-facing content in the tool's own order (dsh-mcp-client `projectContent`: text runs split
    /// by images at their position) and `content` is only the text form for the UI and spill policy.
    Tool { id: String, content: String, is_error: bool, parts: Vec<Part> },
    /// A complete new system prompt recorded in history (dsh `systemPromptUpdate: "in-history"`,
    /// deepseek-flash): the top-level system stays, so the cached prefix survives a mode switch.
    System(String),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    /// Total prompt tokens (cache hit + miss).
    pub prompt: u64,
    pub cache_hit: u64,
    pub output: u64,
}

pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub schema: Json,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Stop {
    End,
    ToolUse,
    MaxTokens,
}

pub struct Reply {
    pub blocks: Vec<Block>,
    pub stop: Stop,
    pub usage: Usage,
}

/// The error text of a request or turn stopped by its abort flag.
pub const ABORTED: &str = "已被用户中止";
