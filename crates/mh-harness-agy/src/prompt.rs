//! The texts agy 1.5.12 puts around a conversation: the system prompt (rendered from
//! `upstream/system.md`), the tool declarations (`upstream/tools.json`), the `<USER_REQUEST>` /
//! `<SYSTEM_MESSAGE>` wrappers, the checkpoint (compaction) prompt, and the local time stamps
//! they carry.

use mh_core::json::Json;
use mh_core::msg::ToolDef;
use std::path::{Path, PathBuf};

pub const SYSTEM: &str = include_str!("upstream/system.md");
pub const MCP_HEAD: &str = include_str!("upstream/mcp_head.md");
pub const CHECKPOINT: &str = include_str!("upstream/checkpoint.md");
pub const CHECKPOINT_ON_DEMAND: &str = include_str!("upstream/checkpoint_on_demand.md");
const TOOLS: &str = include_str!("upstream/tools.json");

/// The two sentences agy puts before the skill list (only when there is one).
const SKILLS_HEAD: &str = "\nIf a skill seems relevant to your current task, you MUST read its `SKILL.md` instructions before proceeding. You may skip this step only if you are delegating the skill-related task to a subagent that will read and follow the instructions itself.\n\nWhen viewing these skill files, always use the exact path provided in the \"Available skills\" list below.\n\nAvailable skills:\n";

/// The history a checkpoint leaves (captured: `/compact`, then the next request).
pub const SUMMARY_HEAD: &str = "<CONTEXT_SUMMARY>\nThe following is a summary of the conversation history that has been truncated to fit within the context window:\n";
pub const USER_REQUESTS_HEAD: &str = "# User Requests\nThe following were the most recent user requests in chronological order:\n";
pub const RUNNING_TASKS_HEAD: &str = "# Running Background Tasks\nThe following background tasks were running at the time this checkpoint was created.\nUse the manage_task tool to interact with them (e.g. to kill them or check their status).\n";
/// agy checkpointer `max_user_requests`.
pub const MAX_USER_REQUESTS: usize = 10;

/// What a subagent of a `define_subagent` type runs with, after its own prompt and the root's
/// `<user_information>`, `<messaging>`, `<artifacts>`, `<guidelines>`, `<communication_style>`.
const SUBAGENT_REMINDER: &str = "<subagent_reminder>\nYou are running as a subagent, invoked by a caller agent (name: \"parent\", id: \"{{PARENT_ID}}\"). You MUST use send_message to communicate all results, reports, and updates back to the caller. Your response is NOT automatically relayed \u{2014} if you do not call send_message, the caller will only know that you have gone idle. Always use the caller's id as the Recipient.\n\nText you generate outside of send_message will NOT be seen by the caller, so keep them brief. Put all important information \u{2014} findings, summaries, conclusions \u{2014} into your send_message calls instead. You can also share files by including their absolute paths in your message; the caller can then read them directly.\n</subagent_reminder>";

#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub path: String,
    pub description: String,
}

/// What the harness fills into the system prompt.
#[derive(Clone, Debug, Default)]
pub struct Vars {
    pub os: String,
    pub workspaces: Vec<String>,
    pub cwd: String,
    pub app_data_dir: String,
    pub conversation_id: String,
    pub skills: Vec<Skill>,
    /// (server, lazy tool names) in order.
    pub mcp: Vec<(String, Vec<String>)>,
}

/// agy's name for the OS (`Operating System: mac`).
pub fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "mac",
        o => o,
    }
}

/// `$SHELL`'s basename (agy: `Shell: zsh`).
pub fn shell_name() -> String {
    let s = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    Path::new(&s).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "sh".into())
}

pub fn render_mcp(servers: &[(String, Vec<String>)]) -> String {
    if servers.is_empty() {
        return String::new();
    }
    let mut s = MCP_HEAD.to_string();
    for (name, tools) in servers {
        s.push_str(&format!("# {}\nLazy:\n", name));
        for t in tools {
            s.push_str(t);
            s.push('\n');
        }
    }
    s.push_str("</mcp_servers>\n");
    s
}

pub fn render_skills(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut v: Vec<&Skill> = skills.iter().collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    let mut s = SKILLS_HEAD.to_string();
    for k in v {
        s.push_str(&format!("- {} ({}): {}\n", k.name, k.path, k.description));
    }
    s
}

pub fn render_system(v: &Vars) -> String {
    let ws: String = v.workspaces.iter().map(|w| format!("- {}\n", w)).collect();
    SYSTEM.replace("{{MCP_SERVERS}}", &render_mcp(&v.mcp))
        .replace("{{SKILLS}}", &render_skills(&v.skills))
        .replace("{{OS}}", &v.os)
        .replace("{{WORKSPACES}}", &ws)
        .replace("{{CWD}}", &v.cwd)
        .replace("{{APP_DATA_DIR}}", &v.app_data_dir)
        .replace("{{CONVERSATION_ID}}", &v.conversation_id)
}

/// The declarations of `upstream/tools.json` (agy's order) that `keep` admits.
pub fn tool_defs(keep: &dyn Fn(&str) -> bool) -> Vec<ToolDef> {
    let os = os_name();
    let shell = shell_name();
    let all = Json::parse(TOOLS).expect("upstream/tools.json");
    all.as_arr()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter(|t| keep(t.str("name").unwrap_or("")))
        .map(|t| ToolDef {
            name: t.str("name").unwrap_or("").to_string(),
            description: t.str("description").unwrap_or("").replace("{{OS}}", os).replace("{{SHELL}}", &shell),
            schema: t.get("parameters").cloned().unwrap_or_else(Json::obj),
        })
        .collect()
}

/// `name` and `description` from a SKILL.md's YAML frontmatter.
fn frontmatter(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    let (mut name, mut desc) = (None, None);
    for line in rest[..end].lines() {
        let unq = |v: &str| v.trim().trim_matches('"').trim_matches('\'').to_string();
        if let Some(v) = line.strip_prefix("name:") {
            name = Some(unq(v));
        } else if let Some(v) = line.strip_prefix("description:") {
            desc = Some(unq(v));
        }
    }
    Some((name?, desc.unwrap_or_default()))
}

/// Skills under `dir` (`<dir>/<skill>/SKILL.md`).
pub fn load_skills(dir: &Path) -> Vec<Skill> {
    let mut out = Vec::new();
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return out,
    };
    for e in rd.flatten() {
        let p: PathBuf = e.path().join("SKILL.md");
        if let Ok(t) = std::fs::read_to_string(&p) {
            if let Some((name, description)) = frontmatter(&t) {
                out.push(Skill { name, path: p.to_string_lossy().into_owned(), description });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `gemini-4-neon` + `medium` -> `Gemini 4 Neon (Medium)`.
pub fn model_display(model: &str, effort: &str) -> String {
    let cap = |w: &str| {
        let mut c = w.chars();
        match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => String::new(),
        }
    };
    let name: Vec<String> = model.split('-').filter(|w| !w.is_empty()).map(cap).collect();
    if effort.is_empty() {
        name.join(" ")
    } else {
        format!("{} ({})", name.join(" "), cap(effort))
    }
}

/// A user message as agy sends it. `model`: the human-readable model name of the first message
/// (agy's `Model Selection` settings change).
pub fn user_request(text: &str, now: &str, model: Option<&str>) -> String {
    let mut s = format!("<USER_REQUEST>\n{}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: {}.\n</ADDITIONAL_METADATA>", text, now);
    if let Some(m) = model {
        s.push_str(&format!("\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to {}. No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>", m));
    }
    s
}

pub const PRIORITY_LOW: &str = "MESSAGE_PRIORITY_LOW";
pub const PRIORITY_NORMAL: &str = "MESSAGE_PRIORITY_NORMAL";
pub const PRIORITY_HIGH: &str = "MESSAGE_PRIORITY_HIGH";

/// A message from the system or another agent, as a user content.
pub fn system_message(sender: &str, priority: &str, content: &str, utc: &str) -> String {
    format!("The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp={} sender={} priority={} content={}\n</SYSTEM_MESSAGE>", utc, sender, priority, content)
}

/// `<tag>...</tag>` with its newline (the root prompt's last section, `user_information`, has none).
fn section(s: &str, tag: &str) -> String {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    match (s.find(&open), s.find(&close)) {
        (Some(a), Some(b)) if b > a => format!("{}\n", &s[a..b + close.len()]),
        _ => String::new(),
    }
}

/// A subagent's system prompt. `kind`: a `define_subagent` type's `SystemPrompt` (captured);
/// None is `self`: the root prompt plus the reminder (inferred). `root` is the root prompt
/// rendered for the subagent's conversation id.
pub fn subagent_system(root: &str, kind: Option<&str>, parent: &str) -> String {
    let reminder = SUBAGENT_REMINDER.replace("{{PARENT_ID}}", parent);
    match kind {
        None => format!("{}\n{}", root.trim_end_matches('\n'), reminder),
        Some(sp) => {
            let mut s = format!("<Agent System Instructions>\n{}\n</Agent System Instructions>\n", sp);
            for t in ["user_information", "messaging", "artifacts", "guidelines", "communication_style"] {
                s.push_str(&section(root, t));
            }
            s + &reminder
        }
    }
}

/// Go `encoding/json` (compact, `<>&` escaped) — agy's tool-result JSON.
pub fn go_json(j: &Json) -> String {
    j.to_string().replace('&', "\\u0026").replace('<', "\\u003c").replace('>', "\\u003e")
}

/// Go `protojson` multiline (two-space indent, two spaces after the colon) — agy's snapshots.
pub fn protojson(j: &Json, indent: usize) -> String {
    let pad = "  ".repeat(indent + 1);
    let end = "  ".repeat(indent);
    match j {
        Json::Obj(m) if !m.is_empty() => {
            let items: Vec<String> = m.iter().map(|(k, v)| format!("{}{}:  {}", pad, Json::Str(k.clone()).to_string(), protojson(v, indent + 1))).collect();
            format!("{{\n{}\n{}}}", items.join(",\n"), end)
        }
        Json::Arr(a) if !a.is_empty() => {
            let items: Vec<String> = a.iter().map(|v| format!("{}{}", pad, protojson(v, indent + 1))).collect();
            format!("[\n{}\n{}]", items.join(",\n"), end)
        }
        v => v.to_string(),
    }
}

/// Go `time.Duration` text of whole seconds (`6s`, `1m5s`, `2h0m3s`).
pub fn go_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{}h{}m{}s", h, m, s)
    } else if m > 0 {
        format!("{}m{}s", m, s)
    } else {
        format!("{}s", s)
    }
}

/// `file://` URI of an absolute path.
pub fn file_uri(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{}", s)
    } else {
        format!("file:///{}", s)
    }
}

/// The checkpoint request's last user content.
pub fn checkpoint_prompt(on_demand: bool) -> String {
    if on_demand {
        format!("{}{}", CHECKPOINT, CHECKPOINT_ON_DEMAND)
    } else {
        CHECKPOINT.to_string()
    }
}

// ---- time ----

#[cfg(unix)]
fn gmtoff(t: i64) -> i64 {
    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        mday: i32,
        mon: i32,
        year: i32,
        wday: i32,
        yday: i32,
        isdst: i32,
        gmtoff: i64,
        zone: *const u8,
        _pad: [u64; 4],
    }
    extern "C" {
        fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
    }
    let mut tm: Tm = unsafe { std::mem::zeroed() };
    if unsafe { localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.gmtoff
}

#[cfg(not(unix))]
fn gmtoff(_t: i64) -> i64 {
    0
}

fn civil(t: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, (secs / 3600) as u32, (secs / 60 % 60) as u32, (secs % 60) as u32)
}

/// RFC 3339 for unix time `t` at offset `off` seconds (`Z` when `utc`).
pub fn rfc3339(t: i64, off: i64, utc: bool) -> String {
    let (y, mo, d, h, mi, s) = civil(t + off);
    let base = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", y, mo, d, h, mi, s);
    if utc {
        return base + "Z";
    }
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    format!("{}{}{:02}:{:02}", base, sign, a / 3600, a / 60 % 60)
}

pub fn now_secs() -> i64 {
    (mh_core::util::now_ms() / 1000) as i64
}

/// Local time with offset (`2026-12-15T17:36:30+08:00`).
pub fn local_now() -> String {
    let t = now_secs();
    rfc3339(t, gmtoff(t), false)
}

/// UTC with protojson's fraction (`2026-12-15T13:49:46.247007Z`) of unix micros `us`.
pub fn utc_proto(us: u64) -> String {
    let base = rfc3339((us / 1_000_000) as i64, 0, true);
    let f = us % 1_000_000;
    let frac = if f == 0 {
        String::new()
    } else if f % 1000 == 0 {
        format!(".{:03}", f / 1000)
    } else {
        format!(".{:06}", f)
    };
    format!("{}{}Z", &base[..base.len() - 1], frac)
}

pub fn now_micros() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

/// UTC (`2026-12-15T09:38:50Z`).
pub fn utc_now() -> String {
    rfc3339(now_secs(), 0, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_without_placeholders() {
        let v = Vars { os: "linux".into(), workspaces: vec!["/w".into()], cwd: "/w".into(), app_data_dir: "/a".into(), conversation_id: "c".into(), skills: vec![], mcp: vec![] };
        let s = render_system(&v);
        assert!(!s.contains("{{"), "left a placeholder");
        assert!(s.contains("Active Workspaces:\n- /w\nCommand Working Directory: /w\n"));
        assert!(s.contains("Artifact Directory Path: /a/brain/c\n</user_information>"));
        assert!(!s.contains("<mcp_servers>") && !s.contains("Available skills"));
    }

    #[test]
    fn mcp_and_skills() {
        let m = render_mcp(&[("example".into(), vec!["echo".into(), "add".into()])]);
        assert!(m.starts_with("<mcp_servers>\n") && m.ends_with("```\n# example\nLazy:\necho\nadd\n</mcp_servers>\n"));
        let s = render_skills(&[Skill { name: "b".into(), path: "/p/b".into(), description: "B".into() }, Skill { name: "a".into(), path: "/p/a".into(), description: "A".into() }]);
        assert!(s.ends_with("Available skills:\n- a (/p/a): A\n- b (/p/b): B\n"));
    }

    #[test]
    fn tools_in_agy_order() {
        let d = tool_defs(&|_| true);
        let names: Vec<&str> = d.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["read_file", "run_command", "manage_task", "send_message", "invoke_subagent", "define_subagent", "manage_subagents", "write_file", "edit_file", "ask_question", "call_mcp_tool", "list_resources", "read_resource"]);
        assert!(!d[1].description.contains("{{"));
    }

    #[test]
    fn go_texts() {
        let j = Json::obj().with("a", "x<y&z").with("n", 4u64).with("l", Json::Arr(vec!["u".into()]));
        assert_eq!(go_json(&j), r#"{"a":"x\u003cy\u0026z","n":4,"l":["u"]}"#);
        assert_eq!(protojson(&j, 0), "{\n  \"a\":  \"x<y&z\",\n  \"n\":  4,\n  \"l\":  [\n    \"u\"\n  ]\n}");
        assert_eq!(go_duration(6), "6s");
        assert_eq!(go_duration(65), "1m5s");
        assert_eq!(utc_proto(1797342586247007), "2026-12-15T13:49:46.247007Z");
        assert_eq!(utc_proto(1797342586000000), "2026-12-15T13:49:46Z");
        let root = "<identity>\ni\n</identity>\n<artifacts>\nA\n</artifacts>\n<messaging>\nM\n</messaging>\n<user_information>\nU\n</user_information>"; // the real prompt ends without a newline
        let s = subagent_system(root, Some("SP"), "P");
        assert!(s.starts_with("<Agent System Instructions>\nSP\n</Agent System Instructions>\n<user_information>\nU\n</user_information>\n<messaging>\nM\n</messaging>\n<artifacts>\nA\n</artifacts>\n<subagent_reminder>\nYou are running as a subagent, invoked by a caller agent (name: \"parent\", id: \"P\")."));
        assert!(s.ends_with("read them directly.\n</subagent_reminder>"));
    }

    #[test]
    fn wrappers() {
        assert_eq!(model_display("gemini-4-neon", "medium"), "Gemini 4 Neon (Medium)");
        let u = user_request("hi", "2026-12-15T17:36:30+08:00", None);
        assert_eq!(u, "<USER_REQUEST>\nhi\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-15T17:36:30+08:00.\n</ADDITIONAL_METADATA>");
        assert_eq!(rfc3339(1797327410, 8 * 3600, false), "2026-12-15T17:36:50+08:00");
        assert_eq!(rfc3339(1797327410, 0, true), "2026-12-15T09:36:50Z");
        assert_eq!(frontmatter("---\nname: x\ndescription: \"d\"\n---\nbody"), Some(("x".into(), "d".into())));
    }
}
