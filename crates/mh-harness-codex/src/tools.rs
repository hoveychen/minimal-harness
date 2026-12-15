//! The tool set codex offers on the classic path (`core/src/tools/spec.rs` with the trimmed
//! features) and the handlers behind it: unified exec (`exec_command`, `write_stdin`), the freeform
//! `apply_patch` (gpt-5.5 only), `update_plan` (off by default) and `view_image`.
//!
//! Declarations are codex's own (`upstream/tools.json`, captured from codex 0.177.4 requests), in
//! codex's order: exec_command, write_stdin, update_plan, apply_patch, view_image.

use crate::exec::Exec;
use mh_core::json::Json;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const TOOLS_JSON: &str = include_str!("upstream/tools.json");

/// The tools array for the request.
pub fn declarations(update_plan: bool, apply_patch: bool) -> Json {
    let all = Json::parse(TOOLS_JSON).expect("upstream/tools.json");
    let keep: Vec<Json> = all
        .as_arr()
        .map(|v| v.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter(|t| match t.str("name").unwrap_or("") {
            "update_plan" => update_plan,
            "apply_patch" => apply_patch,
            _ => true,
        })
        .cloned()
        .collect();
    Json::Arr(keep)
}

/// What a call produced: the `output` field of its `*_call_output` item, the text the UI shows,
/// whether it failed, and (update_plan) the plan for a `todos` event.
pub struct Out {
    pub output: Json,
    pub text: String,
    pub is_error: bool,
    pub todos: Option<Json>,
}

impl Out {
    fn text(s: String, is_error: bool) -> Out {
        Out { output: Json::Str(s.clone()), text: s, is_error, todos: None }
    }
}

/// A model tool call: function (`arguments` JSON text) or custom (`input` text).
pub struct Call {
    pub custom: bool,
    pub call_id: String,
    pub name: String,
    pub payload: String,
}

impl Call {
    pub fn from_item(it: &Json) -> Option<Call> {
        match it.str("type")? {
            "function_call" => Some(Call { custom: false, call_id: it.str("call_id").unwrap_or("").into(), name: it.str("name").unwrap_or("").into(), payload: it.str("arguments").unwrap_or("").into() }),
            "custom_tool_call" => Some(Call { custom: true, call_id: it.str("call_id").unwrap_or("").into(), name: it.str("name").unwrap_or("").into(), payload: it.str("input").unwrap_or("").into() }),
            _ => None,
        }
    }
}

pub struct Ctx<'a> {
    pub exec: &'a Exec,
    pub cwd: &'a Path,
    pub update_plan: bool,
    pub apply_patch: bool,
}

fn parse_args(s: &str) -> Result<Json, Out> {
    // serde_json of `{}` on an empty string fails in codex too
    Json::parse(s).map_err(|e| Out::text(format!("failed to parse function arguments: {}", e), true))
}

pub fn run(ctx: &Ctx, call: &Call, abort: &AtomicBool) -> Out {
    if call.custom {
        return match call.name.as_str() {
            "apply_patch" if ctx.apply_patch => {
                let (t, ok) = crate::apply_patch::run(&call.payload, ctx.cwd);
                Out::text(t, !ok)
            }
            n => Out::text(format!("unsupported custom tool call: {}", n), true),
        };
    }
    let args = match call.name.as_str() {
        "exec_command" | "write_stdin" | "view_image" | "update_plan" => match parse_args(&call.payload) {
            Ok(a) => a,
            Err(o) => return o,
        },
        n => return Out::text(format!("unsupported call: {}", n), true),
    };
    match call.name.as_str() {
        "exec_command" => {
            let (t, e) = ctx.exec.exec_command(&args, ctx.cwd, abort);
            Out::text(t, e)
        }
        "write_stdin" => {
            let (t, e) = ctx.exec.write_stdin(&args, abort);
            Out::text(t, e)
        }
        "update_plan" if ctx.update_plan => update_plan(&args),
        "view_image" => view_image(&args, ctx.cwd),
        n => Out::text(format!("unsupported call: {}", n), true),
    }
}

/// `handlers/plan.rs`: validate, report the plan, answer "Plan updated".
fn update_plan(args: &Json) -> Out {
    let bad = |m: &str| Out::text(format!("failed to parse function arguments: {}", m), true);
    let Some(plan) = args.get("plan").and_then(|p| p.as_arr()) else { return bad("missing field `plan`") };
    let mut todos = Vec::new();
    for p in plan {
        let Some(step) = p.str("step") else { return bad("missing field `step`") };
        let status = match p.str("status") {
            Some(s @ ("pending" | "in_progress" | "completed")) => s,
            Some(s) => return bad(&format!("unknown variant `{}`, expected one of `pending`, `in_progress`, `completed`", s)),
            None => return bad("missing field `status`"),
        };
        todos.push(Json::obj().with("content", step).with("status", status));
    }
    let mut o = Out::text("Plan updated".into(), false);
    o.todos = Some(Json::Arr(todos));
    o
}

fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        Some("image/png")
    } else if b.starts_with(&[255, 216, 255]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

pub fn b64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// `handlers/view_image.rs`: the image as an `input_image` content item (detail high).
fn view_image(args: &Json, cwd: &Path) -> Out {
    let Some(path) = args.str("path") else { return Out::text("failed to parse function arguments: missing field `path`".into(), true) };
    match args.str("detail") {
        None | Some("high") | Some("original") => {}
        Some(d) => return Out::text(format!("view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `{}`", d), true),
    }
    let p = cwd.join(path);
    let shown = p.to_string_lossy().into_owned();
    let meta = match std::fs::metadata(&p) {
        Ok(m) => m,
        Err(e) => return Out::text(format!("unable to locate image at `{}`: {}", shown, e), true),
    };
    if !meta.is_file() {
        return Out::text(format!("image path `{}` is not a file", shown), true);
    }
    let bytes = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) => return Out::text(format!("unable to read image at `{}`: {}", shown, e), true),
    };
    let Some(mime) = sniff(&bytes) else { return Out::text("unable to process image: invalid or unsupported image data".into(), true) };
    let url = format!("data:{};base64,{}", mime, b64(&bytes));
    let item = Json::obj().with("type", "input_image").with("image_url", url).with("detail", "high");
    Out { output: Json::Arr(vec![item]), text: format!("<image data URL omitted: {} bytes>", bytes.len()), is_error: false, todos: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_sets() {
        let names = |j: Json| j.as_arr().unwrap().iter().map(|t| t.str("name").unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(declarations(false, true)), ["exec_command", "write_stdin", "apply_patch", "view_image"]);
        assert_eq!(names(declarations(true, true)), ["exec_command", "write_stdin", "update_plan", "apply_patch", "view_image"]);
        assert_eq!(names(declarations(false, false)), ["exec_command", "write_stdin", "view_image"]);
    }

    #[test]
    fn base64() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn plan_and_images() {
        let o = update_plan(&Json::parse(r#"{"plan":[{"step":"a","status":"in_progress"}]}"#).unwrap());
        assert_eq!(o.text, "Plan updated");
        assert_eq!(o.todos.unwrap().to_string(), r#"[{"content":"a","status":"in_progress"}]"#);
        assert!(update_plan(&Json::parse(r#"{"plan":[{"step":"a","status":"x"}]}"#).unwrap()).is_error);
        let d = std::env::temp_dir().join(format!("mh-codex-img-{}", mh_core::util::rand64()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.png"), [137, 80, 78, 71, 13, 10, 26, 10, 0]).unwrap();
        std::fs::write(d.join("b.txt"), "hi").unwrap();
        let o = view_image(&Json::parse(r#"{"path":"a.png"}"#).unwrap(), &d);
        assert!(!o.is_error);
        assert_eq!(o.output.as_arr().unwrap()[0].str("image_url").unwrap(), "data:image/png;base64,iVBORw0KGgoA");
        assert_eq!(view_image(&Json::parse(r#"{"path":"b.txt"}"#).unwrap(), &d).text, "unable to process image: invalid or unsupported image data");
        assert!(view_image(&Json::parse(r#"{"path":"."}"#).unwrap(), &d).text.ends_with("is not a file"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
