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

/// agy's compacted-history preamble (binary string) and its background-task section.
pub const COMPACTED_HEAD: &str = "Steps up to STEP_%d were compacted to fit the context window. Preserved below: the initial user request, the latest agent checkpoint summary, user messages, and a one-line log of the agent's actions. Tool outputs and agent reasoning from this range are omitted.";
pub const RUNNING_TASKS_HEAD: &str = "# Running Background Tasks\nThe following background tasks were running at the time this checkpoint was created.\nUse the manage_task tool to interact with them (e.g. to kill them or check their status).\n";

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
    fn wrappers() {
        assert_eq!(model_display("gemini-4-neon", "medium"), "Gemini 4 Neon (Medium)");
        let u = user_request("hi", "2026-12-15T17:36:30+08:00", None);
        assert_eq!(u, "<USER_REQUEST>\nhi\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-15T17:36:30+08:00.\n</ADDITIONAL_METADATA>");
        assert_eq!(rfc3339(1797327410, 8 * 3600, false), "2026-12-15T17:36:50+08:00");
        assert_eq!(rfc3339(1797327410, 0, true), "2026-12-15T09:36:50Z");
        assert_eq!(frontmatter("---\nname: x\ndescription: \"d\"\n---\nbody"), Some(("x".into(), "d".into())));
    }
}
