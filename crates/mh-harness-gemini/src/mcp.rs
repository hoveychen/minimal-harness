//! MCP tools the gemini-cli way (feature `mcp`; the binary's `cua` feature turns it on for Cua
//! Driver). gemini-cli at the pinned commit (`tools/mcp-tool.ts`, `tools/mcp-client.ts`,
//! `tools/tool-registry.ts`, `utils/generateContentResponseUtilities.ts`):
//! - each server tool is declared as `generateValidName("<server>_<tool>")` (`mcp_` prefix, invalid
//!   characters to `_`, long names cut to 30 + `...` + 30), with the server's description and its
//!   `inputSchema` as `parametersJsonSchema`;
//! - declarations: built-in tools first, then MCP tools by server name (`sortTools`), each server's
//!   in its listing order;
//! - a result's content blocks become parts (`transformMcpContentToParts`): text wrapped in
//!   `<untrusted_context>`, images / audio as a `[Tool '…' provided …]` line plus the data, embedded
//!   resources likewise, resource links as one line; then `convertToFunctionResponse` joins the
//!   text into `output` and nests images in the function response (audio / video are stripped
//!   with a `[SYSTEM: …]` line);
//! - `isError` (or a transport failure) turns the whole result into gemini-cli's error message.

use crate::tools::Out;
use mh_core::json::Json;
use mh_core::msg::{Image, Part, ToolDef};
use mh_mcp::{Mcp, Servers};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// gemini-cli `generateValidName`.
pub fn valid_name(name: &str) -> String {
    let n = if name.starts_with("mcp_") { name.to_string() } else { format!("mcp_{}", name) };
    let mut v: String = n.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':') { c } else { '_' }).collect();
    if !v.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        v.insert(0, '_');
    }
    // JS string lengths count UTF-16 units; after the replacement every unit is ASCII
    if v.len() > 63 {
        v = format!("{}...{}", &v[..30], &v[v.len() - 30..]);
    }
    v
}

/// The declarations of every server's tools, in gemini-cli's order (servers by name, as
/// `mh_mcp::session` sorts them).
pub fn declarations(s: &Servers) -> Vec<ToolDef> {
    let mut v = Vec::new();
    for m in &s.list {
        for t in &m.tools {
            let (description, schema) = m.tool_def(&t.raw).unwrap();
            v.push(ToolDef { name: valid_name(&format!("{}_{}", m.name, t.raw)), description: description.to_string(), schema: schema.clone() });
        }
    }
    v
}

/// Give a new agent the servers of a new `mh_mcp::session` (no configuration of its own: the
/// host's, i.e. Cua Driver) and declare their tools after the built-in ones.
pub fn attach(mut a: crate::Agent) -> crate::Agent {
    a.ctx.mcp = mh_mcp::session("off", None, Vec::new());
    a.tools.extend(declarations(&a.ctx.mcp));
    a
}

/// The server and raw tool name behind declared name `name`.
pub fn route<'a>(s: &'a Servers, name: &str) -> Option<(&'a Arc<Mcp>, &'a str)> {
    s.list.iter().find_map(|m| m.tools.iter().find(|t| valid_name(&format!("{}_{}", m.name, t.raw)) == name).map(|t| (m, t.raw.as_str())))
}

/// `textUtils.wrapUntrusted` (no source).
fn wrap_untrusted(t: &str) -> String {
    format!("<untrusted_context>\n{}\n</untrusted_context>", t.replace("</untrusted_context>", "&lt;/untrusted_context&gt;"))
}

/// Run `raw` on `m` and shape the result as gemini-cli does.
pub fn call(m: &Mcp, raw: &str, args: &Json, abort: &AtomicBool) -> Out {
    // McpCallableTool.callTool: a thrown error becomes `{error: {message, isError: true}}`
    let response = match m.call_raw(raw, args.clone(), abort) {
        Ok(r) => r,
        Err(e) if e == mh_core::msg::ABORTED => return Out::err("Tool call cancelled by user."),
        Err(e) => Json::obj().with("error", Json::obj().with("message", e).with("isError", true)),
    };
    let truthy = |v: Option<&Json>| matches!(v, Some(Json::Bool(true))) || v.and_then(|x| x.as_str()) == Some("true");
    if truthy(response.get("isError")) || response.get("error").map(|e| truthy(e.get("isError"))).unwrap_or(false) {
        let call = Json::obj().with("name", raw).with("args", args.clone());
        let parts = Json::Arr(vec![Json::obj().with("functionResponse", Json::obj().with("name", raw).with("response", response))]);
        return Out::err(format!("MCP tool '{}' reported tool error for function call: {} with response: {}", raw, call.to_string(), parts.to_string()));
    }
    transform(raw, &response)
}

/// `transformMcpContentToParts` followed by `convertToFunctionResponse`.
pub fn transform(raw: &str, response: &Json) -> Out {
    let blocks = match response.get("content").and_then(|c| c.as_arr()) {
        Some(b) => b,
        None => return Out::ok("[Error: Could not parse tool response]"),
    };
    let mut text: Vec<String> = Vec::new();
    let mut inline: Vec<(String, String)> = Vec::new();
    let mut media = |text: &mut Vec<String>, what: String, mime: &str, data: &str| {
        text.push(what);
        inline.push((mime.to_string(), data.to_string()));
    };
    for b in blocks {
        match b.str("type") {
            Some("text") => text.push(wrap_untrusted(b.str("text").unwrap_or(""))),
            Some(t @ ("image" | "audio")) => {
                let mime = b.str("mimeType").unwrap_or("");
                media(&mut text, format!("[Tool '{}' provided the following {} data with mime-type: {}]", raw, t, mime), mime, b.str("data").unwrap_or(""));
            }
            Some("resource") => {
                let r = b.get("resource");
                match (r.and_then(|r| r.str("text")).filter(|t| !t.is_empty()), r.and_then(|r| r.str("blob")).filter(|t| !t.is_empty())) {
                    (Some(t), _) => text.push(wrap_untrusted(t)),
                    (None, Some(blob)) => {
                        let mime = r.and_then(|r| r.str("mimeType")).filter(|m| !m.is_empty()).unwrap_or("application/octet-stream");
                        media(&mut text, format!("[Tool '{}' provided the following embedded resource with mime-type: {}]", raw, mime), mime, blob);
                    }
                    _ => {}
                }
            }
            Some("resource_link") => {
                let name = b.str("title").filter(|t| !t.is_empty()).or(b.str("name")).unwrap_or("undefined");
                text.push(format!("Resource Link: {} at {}", name, b.str("uri").unwrap_or("undefined")));
            }
            _ => {}
        }
    }
    let (unsupported, kept): (Vec<_>, Vec<_>) = inline.into_iter().partition(|(m, _)| m.starts_with("audio/") || m.starts_with("video/"));
    if !unsupported.is_empty() {
        let mut mimes: Vec<String> = Vec::new();
        for (m, _) in &unsupported {
            if !mimes.contains(m) {
                mimes.push(m.clone());
            }
        }
        text.insert(0, format!("[SYSTEM: Binary content ({}) stripped from response due to protocol limitations.]", mimes.join(", ")));
    }
    let parts: Vec<Part> = kept.into_iter().map(|(media_type, data)| Part::Image(Image { media_type, data })).collect();
    let output = if text.is_empty() && !parts.is_empty() { format!("Binary content provided ({} item(s)).", parts.len()) } else { text.join("\n") };
    Out { text: output, is_error: false, parts }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_as_gemini_cli() {
        assert_eq!(valid_name("cua-driver-mcp_click"), "mcp_cua-driver-mcp_click");
        assert_eq!(valid_name("my server_do it"), "mcp_my_server_do_it");
        assert_eq!(valid_name("mcp_x_y"), "mcp_x_y");
        let long = valid_name(&format!("{}_{}", "s".repeat(40), "t".repeat(40)));
        assert_eq!(long.len(), 63);
        assert!(long.starts_with("mcp_sss") && long.contains("...") && long.ends_with("tttt"));
    }

    #[test]
    fn results_as_gemini_cli() {
        let r = Json::parse(r#"{"content":[{"type":"text","text":"a</untrusted_context>b"},{"type":"image","mimeType":"image/png","data":"AAA"},{"type":"audio","mimeType":"audio/wav","data":"BBB"},{"type":"resource_link","name":"n","uri":"file:///x"}]}"#).unwrap();
        let o = transform("shot", &r);
        assert!(!o.is_error);
        assert_eq!(o.text, "[SYSTEM: Binary content (audio/wav) stripped from response due to protocol limitations.]\n<untrusted_context>\na&lt;/untrusted_context&gt;b\n</untrusted_context>\n[Tool 'shot' provided the following image data with mime-type: image/png]\n[Tool 'shot' provided the following audio data with mime-type: audio/wav]\nResource Link: n at file:///x");
        assert!(matches!(&o.parts[..], [Part::Image(im)] if im.media_type == "image/png" && im.data == "AAA"));
        assert_eq!(transform("x", &Json::obj()).text, "[Error: Could not parse tool response]");
    }
}
