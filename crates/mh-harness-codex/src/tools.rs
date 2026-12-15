//! The tools the model calls directly in code mode (the `functions` namespace of the
//! `additional_tools` item, `upstream/code_mode_tools.json`): the freeform `exec` (JavaScript, see
//! [`crate::code_mode`]), `wait` and `send_message_to_user_async`. Everything else — unified exec,
//! `apply_patch`, `view_image`, the clock and MCP resource tools — is a nested tool on `tools.*`.

use crate::code_mode::{CodeMode, Out};
use crate::exec;
use mh_core::json::Json;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// A model tool call: function (`arguments` JSON text) or custom (`input` text).
pub struct Call {
    pub custom: bool,
    pub call_id: String,
    pub name: String,
    pub payload: String,
}

impl Call {
    pub fn from_item(it: &Json) -> Option<Call> {
        let (custom, key) = match it.str("type")? {
            "function_call" => (false, "arguments"),
            "custom_tool_call" => (true, "input"),
            _ => return None,
        };
        Some(Call { custom, call_id: it.str("call_id").unwrap_or("").into(), name: it.str("name").unwrap_or("").into(), payload: it.str(key).unwrap_or("").into() })
    }
}

/// `send_message_to_user_async` (`deny_unknown_fields { message: String }`): the trimmed message.
pub fn user_message(raw: &str) -> Result<String, String> {
    let args = Json::parse(raw).map_err(|e| format!("failed to parse function arguments: {e}"))?;
    let Json::Obj(m) = &args else { return Err(format!("failed to parse function arguments: {}", exec::invalid_type(&args, "struct SendMessageToUserAsyncArgs"))) };
    let mut msg = None;
    for (k, v) in m {
        match k.as_str() {
            "message" => msg = Some(exec::as_string(v).map_err(|e| exec::perr_raw(e, raw, Some(k)))?),
            _ => return Err(exec::perr_raw(format!("unknown field `{k}`, expected `message`"), raw, Some(k))),
        }
    }
    let msg = msg.ok_or_else(|| exec::perr_raw("missing field `message`".into(), raw, None))?;
    let msg = msg.trim();
    if msg.is_empty() {
        return Err("message must not be empty".into());
    }
    Ok(msg.to_string())
}

/// Run one top-level call; `say` receives what `send_message_to_user_async` delivers.
pub fn run(cm: &Arc<CodeMode>, call: &Call, abort: &AtomicBool, say: &mut dyn FnMut(&str)) -> Out {
    match (call.name.as_str(), call.custom) {
        ("exec", true) => cm.exec(&call.call_id, &call.payload, abort),
        ("exec", false) => Out::text("exec expects raw JavaScript source text".into(), true),
        ("wait", false) => cm.wait(&call.payload, abort),
        ("wait", true) => Out::text("wait expects JSON arguments".into(), true),
        ("send_message_to_user_async", false) => match user_message(&call.payload) {
            Ok(m) => {
                say(&m);
                Out::text(r#"{"accepted":true}"#.into(), false)
            }
            Err(e) => Out::text(e, true),
        },
        ("send_message_to_user_async", true) => Out::text("send_message_to_user_async handler received unsupported payload".into(), true),
        (n, true) => Out::text(format!("unsupported custom tool call: {n}"), true),
        (n, false) => Out::text(format!("unsupported call: {n}"), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_messages() {
        assert_eq!(user_message(r#"{"message": "  Almost done. "}"#).unwrap(), "Almost done.");
        assert_eq!(user_message(r#"{"message": "  "}"#).unwrap_err(), "message must not be empty");
        assert_eq!(user_message(r#"{}"#).unwrap_err(), "failed to parse function arguments: missing field `message` at line 1 column 2");
        assert!(user_message(r#"{"message":"a","x":1}"#).unwrap_err().starts_with("failed to parse function arguments: unknown field `x`, expected `message`"));
    }
}
