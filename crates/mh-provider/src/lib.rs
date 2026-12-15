//! minimal-harness providers. A provider owns an endpoint, a wire protocol and a way to
//! authenticate, and implements [`mh_core::provider::Provider`]; it never sees how the harness
//! builds its prompt.
//!
//! - [`deepseek`]: DeepSeek's official API — the Anthropic Messages route (`{base}/v1/messages`,
//!   what dsh 0.2.1 uses) and, with the `chat` feature, the OpenAI-compatible chat route.

pub mod deepseek;
