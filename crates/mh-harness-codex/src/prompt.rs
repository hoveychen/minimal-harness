//! What codex puts in front of the conversation: the base instructions (model template, with the
//! `update_plan` sections removed while the tool is off), the `<permissions instructions>` developer
//! message, and the first user message of contextual fragments (AGENTS.md, `<environment_context>`).
//!
//! Sources (codex rust-v0.177.4): `models-manager/models.json` (gpt-5.5 `instructions_template`),
//! `models-manager/prompt.md` (fallback for unknown models), `prompts/src/update_plan_instructions.rs`,
//! `core/src/agents_md.rs`, `codex-home/src/instructions/mod.rs`, `core/src/context/user_instructions.rs`,
//! `core/src/context/environment_context.rs`, `core/src/context/world_state/environment.rs`,
//! `core/src/session/turn_context.rs` (`local_time_context`). Texts in `upstream/` are codex's own,
//! byte for byte.

use std::path::{Path, PathBuf};

pub const GPT_5_5_TEMPLATE: &str = include_str!("upstream/gpt-5.5.md");
pub const FALLBACK_TEMPLATE: &str = include_str!("upstream/prompt.md");
/// `sandbox_mode = danger-full-access`, `approval_policy = never` (the only setting reproduced).
pub const PERMISSIONS: &str = include_str!("upstream/permissions.md");
pub const SUMMARIZATION_PROMPT: &str = include_str!("upstream/compact_prompt.md");
pub const SUMMARY_PREFIX: &str = include_str!("upstream/compact_summary_prefix.md");

/// The model metadata codex uses for the request shape.
#[derive(Clone, Debug)]
pub struct Model {
    pub slug: String,
    /// `models.json` entry (gpt-5.5) vs `model_info_from_slug` fallback.
    pub known: bool,
    pub template: &'static str,
    pub apply_patch: bool,
    pub default_effort: Option<&'static str>,
    /// `reasoning.summary` sent by default (`default_reasoning_summary`; `none` is not sent).
    pub default_summary: Option<&'static str>,
    pub verbosity: Option<&'static str>,
    pub context_window: u64,
}

impl Model {
    pub fn lookup(slug: &str) -> Model {
        if slug == "gpt-5.5" {
            Model { slug: slug.into(), known: true, template: GPT_5_5_TEMPLATE, apply_patch: true, default_effort: Some("medium"), default_summary: None, verbosity: Some("low"), context_window: 272_000 }
        } else {
            Model { slug: slug.into(), known: false, template: FALLBACK_TEMPLATE, apply_patch: false, default_effort: None, default_summary: Some("auto"), verbosity: None, context_window: 272_000 }
        }
    }

    /// `auto_compact_token_limit()`: 90 % of the context window.
    pub fn auto_compact_limit(&self) -> u64 {
        self.context_window * 9 / 10
    }

    pub fn base_instructions(&self, update_plan: bool) -> String {
        if update_plan {
            self.template.to_string()
        } else {
            without_update_plan_instructions(self.template)
        }
    }
}

/// `prompts/src/update_plan_instructions.rs::without_update_plan_instructions`.
pub fn without_update_plan_instructions(instructions: &str) -> String {
    let lines: Vec<&str> = instructions.split_inclusive('\n').collect();
    let mut rendered = String::with_capacity(instructions.len());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index].trim_end();
        if matches!(line, "## Planning" | "## `update_plan`" | "## Plan tool" | "## Plan Mode vs update_plan tool") {
            let end = (index + 1..lines.len()).find(|&n| lines[n].starts_with("# ") || lines[n].starts_with("## ")).unwrap_or(lines.len());
            let is_checklist = line != "## Planning"
                || lines[index..end].iter().any(|l| l.starts_with("You have access to an `update_plan` tool") || l.starts_with("When `update_plan` is available, follow this section"));
            if is_checklist {
                index = end;
                continue;
            }
        }
        if line == "Progress visibility:" && lines.get(index + 1).is_some_and(|l| l.starts_with("If update_plan is available")) {
            index += 2;
            if lines.get(index).is_some_and(|l| l.trim().is_empty()) {
                index += 1;
            }
            continue;
        }
        if line.starts_with("- Use the plan tool ") || line.starts_with("- If you create a checklist or task list,") {
            index += 1;
            while index < lines.len() && (lines[index].starts_with(' ') || lines[index].starts_with('\t')) {
                index += 1;
            }
            continue;
        }
        rendered.push_str(lines[index]);
        index += 1;
    }
    rendered
}

pub fn xml_escape(out: &mut String, v: &str) {
    for ch in v.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

/// `<environment_context>` for one local environment, no sandbox (`PermissionProfile::Disabled`),
/// full filesystem format, time included.
pub fn environment_context(cwd: &Path, shell: &str, date: &str, timezone: &str) -> String {
    let cwd = cwd.to_string_lossy();
    let mut r = String::from("<environment_context>\n  <cwd>");
    xml_escape(&mut r, &cwd);
    r.push_str("</cwd>\n  <shell>");
    xml_escape(&mut r, shell);
    r.push_str("</shell>\n  <current_date>");
    xml_escape(&mut r, date);
    r.push_str("</current_date>\n  <timezone>");
    xml_escape(&mut r, timezone);
    r.push_str("</timezone>\n  <filesystem><workspace_roots><root>");
    xml_escape(&mut r, &cwd);
    r.push_str("</root></workspace_roots><permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile></filesystem>\n</environment_context>");
    r
}

const DOC_NAMES: [&str; 2] = ["AGENTS.override.md", "AGENTS.md"];
/// `DEFAULT_PROJECT_DOC_MAX_BYTES`.
pub const PROJECT_DOC_MAX_BYTES: usize = 32 * 1024;
const AGENTS_MD_SEPARATOR: &str = "\n\n--- project-doc ---\n\n";

fn is_file(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// Global instructions: `$CODEX_HOME/AGENTS.override.md` or `AGENTS.md`, trimmed, first non-empty.
pub fn global_instructions(codex_home: &Path) -> Option<String> {
    for n in DOC_NAMES {
        let p = codex_home.join(n);
        if !is_file(&p) {
            continue;
        }
        if let Ok(d) = std::fs::read(&p) {
            let t = String::from_utf8_lossy(&d).trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

/// Project docs from the nearest ancestor with `.git` down to `cwd` (one per directory,
/// AGENTS.override.md first), within the 32 KiB budget.
pub fn project_docs(cwd: &Path) -> Vec<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let root = cwd.ancestors().find(|d| d.join(".git").exists());
    match root {
        Some(root) => {
            for d in cwd.ancestors() {
                dirs.push(d.to_path_buf());
                if d == root {
                    break;
                }
            }
            dirs.reverse();
        }
        None => dirs.push(cwd.to_path_buf()),
    }
    let mut remaining = PROJECT_DOC_MAX_BYTES;
    let mut out = Vec::new();
    for d in dirs {
        let Some(p) = DOC_NAMES.iter().map(|n| d.join(n)).find(|p| is_file(p)) else { continue };
        if remaining == 0 {
            break;
        }
        let Ok(mut data) = std::fs::read(&p) else { continue };
        data.truncate(remaining);
        let text = String::from_utf8_lossy(&data).into_owned();
        if !text.trim().is_empty() {
            remaining -= data.len();
            out.push(text);
        }
    }
    out
}

/// The AGENTS.md fragment (`# AGENTS.md instructions for <cwd>\n\n<INSTRUCTIONS>\n…\n</INSTRUCTIONS>`),
/// or None when there are no instructions.
pub fn agents_md(cwd: &Path, codex_home: &Path) -> Option<String> {
    let global = global_instructions(codex_home);
    let project = project_docs(cwd);
    if global.is_none() && project.is_empty() {
        return None;
    }
    let mut text = String::new();
    let mut prev = false;
    if let Some(g) = &global {
        text.push_str(g);
        prev = true;
    }
    for (i, p) in project.iter().enumerate() {
        if prev {
            text.push_str(if i == 0 { AGENTS_MD_SEPARATOR } else { "\n\n" });
        }
        text.push_str(p);
        prev = true;
    }
    let dir = if project.is_empty() { String::new() } else { format!(" for {}", cwd.to_string_lossy()) };
    Some(format!("# AGENTS.md instructions{}\n\n<INSTRUCTIONS>\n{}\n</INSTRUCTIONS>", dir, text))
}

// ------------------------------------------------------------------ local time

#[cfg(unix)]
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
}

#[cfg(unix)]
extern "C" {
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
}

fn utc_date(secs: i64) -> String {
    // civil_from_days (Howard Hinnant)
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// IANA name of the system time zone (iana-time-zone 0.1.65: `/etc/localtime` link, then
/// `/etc/timezone`; macOS' CFTimeZone honours `TZ` first).
pub fn timezone() -> Option<String> {
    if cfg!(target_os = "macos") {
        if let Ok(tz) = std::env::var("TZ") {
            let tz = tz.trim_start_matches(':');
            if !tz.is_empty() && tz.contains('/') && !tz.starts_with('/') {
                return Some(tz.to_string());
            }
        }
    }
    if let Ok(l) = std::fs::read_link("/etc/localtime") {
        let s = l.to_string_lossy().into_owned();
        if let Some(i) = s.find("zoneinfo/") {
            return Some(s[i + "zoneinfo/".len()..].to_string());
        }
    }
    std::fs::read_to_string("/etc/timezone").ok().map(|s| s.trim_end().to_string()).filter(|s| !s.is_empty())
}

/// `local_time_context()`: (local `%Y-%m-%d`, IANA zone), or the UTC date and `Etc/UTC`.
pub fn local_time_context() -> (String, String) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    match timezone() {
        Some(tz) => (local_date(now), tz),
        None => (utc_date(now), "Etc/UTC".into()),
    }
}

#[cfg(unix)]
fn local_date(now: i64) -> String {
    let mut tm = Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0, gmtoff: 0, zone: std::ptr::null() };
    if unsafe { localtime_r(&now, &mut tm) }.is_null() {
        return utc_date(now);
    }
    format!("{:04}-{:02}-{:02}", tm.year + 1900, tm.mon + 1, tm.mday)
}

#[cfg(not(unix))]
fn local_date(now: i64) -> String {
    utc_date(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(1_797_328_959), "2026-12-15");
        assert_eq!(utc_date(951_782_400), "2000-02-29");
    }

    #[test]
    fn agents_layout() {
        let d = std::env::temp_dir().join(format!("mh-codex-agents-{}", mh_core::util::rand64()));
        let (home, ws) = (d.join("home"), d.join("ws"));
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(agents_md(&ws, &home), None);
        std::fs::write(home.join("AGENTS.md"), "Global pref: use tabs.\n").unwrap();
        assert_eq!(agents_md(&ws, &home).unwrap(), "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nGlobal pref: use tabs.\n</INSTRUCTIONS>");
        std::fs::write(ws.join("AGENTS.md"), "# Proj\nAlways run make test.\n").unwrap();
        let want = format!("# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\nGlobal pref: use tabs.\n\n--- project-doc ---\n\n# Proj\nAlways run make test.\n\n</INSTRUCTIONS>", ws.display());
        assert_eq!(agents_md(&ws, &home).unwrap(), want);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn plan_sections() {
        let t = "# A\nkeep\n## Planning\nYou have access to an `update_plan` tool x\nmore\n## Next\n- Use the plan tool for y\n  cont\nend\n";
        assert_eq!(without_update_plan_instructions(t), "# A\nkeep\n## Next\nend\n");
    }
}
