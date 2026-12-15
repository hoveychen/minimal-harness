//! Skills, mirroring dsh 0.2.1-rc.2 (dsh-skill, dsh-skill-filesystem, dsh-tool-skill):
//! - roots, by precedence: `<project>/.dsh/skills`, `<project>/.agents/skills`, `$DSH_HOME/skills`
//!   (`~/.dsh/skills`, skipping a top-level `.system`), `$DSH_AGENTS_HOME/skills` (`~/.agents/skills`);
//!   the project root is the nearest ancestor of the working directory holding `.git`, else the
//!   working directory itself;
//! - one level only: `<root>/<dir>/SKILL.md` (resources in `<dir>`) or `<root>/<name>.md`
//!   (resources in `<root>`); YAML frontmatter with required kebab-case `name` and `description`,
//!   optional `disable-model-invocation` / `user-invocable`; anything invalid is skipped;
//! - the catalog is a `<system-reminder>` user message added before a step whenever the listed
//!   entries differ from the last visible catalog (first-publish and replacement templates);
//! - the `skill` tool and a user's `/name` gesture both yield the same `<skill_content>` block.
//!
//! Frontmatter is read with a YAML subset (plain/quoted scalars, `|`/`>` block scalars, booleans);
//! dsh uses a full YAML 1.2 parser. Roots are rescanned before every step instead of watched.

use std::path::{Path, PathBuf};

const CATALOG_DESCRIPTION_MAX: usize = 500;

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub model_invocable: bool,
    pub user_invocable: bool,
    /// The resource base shown to the model (not canonicalized, as dsh).
    pub base: PathBuf,
    pub path: PathBuf,
}

fn home() -> Option<PathBuf> {
    crate::config::home_dir()
}

fn env_dir(var: &str, default: &str) -> Option<PathBuf> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => {
            let v = v.trim();
            Some(if let Some(rest) = v.strip_prefix("~/") { home()?.join(rest) } else { PathBuf::from(v) })
        }
        _ => home().map(|h| h.join(default)),
    }
}

fn project_root(cwd: &Path) -> PathBuf {
    let mut cur = cwd.to_path_buf();
    loop {
        if std::fs::symlink_metadata(cur.join(".git")).is_ok() {
            return cur;
        }
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => return cwd.to_path_buf(),
        }
    }
}

/// (root, skip `.system`) in precedence order.
fn roots(cwd: &Path) -> Vec<(PathBuf, bool)> {
    let proj = project_root(cwd);
    let mut r = vec![(proj.join(".dsh/skills"), false), (proj.join(".agents/skills"), false)];
    if let Some(d) = env_dir("DSH_HOME", ".dsh") {
        r.push((d.join("skills"), true));
    }
    if let Some(d) = env_dir("DSH_AGENTS_HOME", ".agents") {
        r.push((d.join("skills"), false));
    }
    r
}

/// Every valid skill visible from `cwd`, highest precedence first per name, sorted by name.
pub fn discover(cwd: &Path) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for (root, skip_system) in roots(cwd) {
        let mut entries: Vec<(String, PathBuf)> = match std::fs::read_dir(&root) {
            Ok(rd) => rd.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect(),
            Err(_) => continue,
        };
        entries.sort_unstable_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.0.cmp(&b.0)));
        for (name, path) in entries {
            if skip_system && name == ".system" {
                continue;
            }
            let md = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let (file, base) = if md.is_dir() {
                (path.join("SKILL.md"), path.clone())
            } else if md.is_file() && name.ends_with(".md") {
                (path.clone(), root.clone())
            } else {
                continue;
            };
            let Some(s) = parse_file(&file, &base) else { continue };
            if out.iter().any(|o| o.name == s.name) {
                continue; // a higher-precedence skill already has this name
            }
            out.push(s);
        }
    }
    out.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
    out
}

pub fn is_skill_name(s: &str) -> bool {
    !s.is_empty() && s.split('-').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

fn parse_file(file: &Path, base: &Path) -> Option<Skill> {
    let raw = std::fs::read(file).ok()?;
    if raw.iter().take(8192).any(|&b| b == 0) {
        return None;
    }
    let raw = String::from_utf8(raw).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let (data, _) = frontmatter(raw)?;
    let get = |k: &str| data.iter().find(|(kk, _)| kk == k).map(|(_, v)| v);
    let name = match get("name") {
        Some(Val::Str(s)) if !s.is_empty() => s.clone(),
        _ => return None,
    };
    let description = match get("description") {
        Some(Val::Str(s)) if !s.is_empty() => s.clone(),
        _ => return None,
    };
    if !is_skill_name(&name) {
        return None;
    }
    if ["disableModelInvocation", "modelInvocable", "userInvocable"].iter().any(|k| get(k).is_some()) {
        return None;
    }
    let disable = boolean(get("disable-model-invocation"))?;
    let user = boolean(get("user-invocable"))?;
    Some(Skill { name, description, model_invocable: disable != Some(true), user_invocable: user != Some(false), base: base.to_path_buf(), path: file.to_path_buf() })
}

/// dsh `frontmatterBoolean`: Some(None) = absent, None = invalid (skill dropped).
fn boolean(v: Option<&Val>) -> Option<Option<bool>> {
    match v {
        None => Some(None),
        Some(Val::Bool(b)) => Some(Some(*b)),
        Some(Val::Num(n)) if *n == 1.0 => Some(Some(true)),
        Some(Val::Num(n)) if *n == 0.0 => Some(Some(false)),
        Some(Val::Str(s)) => match s.to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(Some(true)),
            "false" | "no" | "off" | "0" => Some(Some(false)),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Val {
    Str(String),
    Bool(bool),
    Num(f64),
    Other,
}

/// Split `---` frontmatter (first and closing lines exactly `---`, `\r` allowed) from the body.
fn frontmatter(raw: &str) -> Option<(Vec<(String, Val)>, &str)> {
    let first = raw.find('\n')?;
    if raw[..first].trim_end_matches('\r') != "---" {
        return None;
    }
    let start = first + 1;
    let mut ls = start;
    loop {
        let nl = raw[ls..].find('\n').map(|i| ls + i);
        let le = nl.unwrap_or(raw.len());
        if raw[ls..le].trim_end_matches('\r') == "---" {
            let body = match nl {
                Some(i) => &raw[i + 1..],
                None => "",
            };
            let data = yaml_map(&raw[start..ls])?;
            return Some((data, body));
        }
        ls = nl? + 1;
    }
}

/// The YAML subset frontmatter needs: a top-level mapping of scalars.
fn yaml_map(src: &str) -> Option<Vec<(String, Val)>> {
    let lines: Vec<&str> = src.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut out = Vec::new();
    let mut i = 0;
    let indent = |l: &str| l.len() - l.trim_start().len();
    while i < lines.len() {
        let l = lines[i];
        if l.trim().is_empty() || l.trim_start().starts_with('#') || indent(l) > 0 {
            i += 1;
            continue;
        }
        let (k, rest) = l.split_once(':')?;
        let key = unquote_key(k.trim());
        let rest = rest.trim();
        i += 1;
        // continuation lines (more indented than the key)
        let mut cont: Vec<&str> = Vec::new();
        while i < lines.len() && (lines[i].trim().is_empty() || indent(lines[i]) > 0) {
            cont.push(lines[i]);
            i += 1;
        }
        while cont.last().map(|l| l.trim().is_empty()).unwrap_or(false) && !rest.starts_with('|') && !rest.starts_with('>') {
            cont.pop();
        }
        let val = if rest.starts_with('|') || rest.starts_with('>') {
            Val::Str(block_scalar(rest, &cont))
        } else if rest.is_empty() {
            if cont.iter().any(|c| { let t = c.trim_start(); t.starts_with("- ") || t.contains(": ") || t.ends_with(':') }) {
                Val::Other
            } else if cont.is_empty() {
                Val::Other // null
            } else {
                Val::Str(fold_plain(&cont.iter().map(|c| c.trim()).collect::<Vec<_>>()))
            }
        } else if rest.starts_with('"') || rest.starts_with('\'') {
            let mut all = rest.to_string();
            for c in &cont {
                all.push('\n');
                all.push_str(c.trim());
            }
            Val::Str(quoted(&all)?)
        } else {
            let first = strip_comment(rest);
            let mut parts = vec![first];
            parts.extend(cont.iter().map(|c| strip_comment(c.trim())));
            let text = fold_plain(&parts);
            if cont.is_empty() { plain(&text) } else { Val::Str(text) }
        };
        out.push((key, val));
    }
    Some(out)
}

fn unquote_key(k: &str) -> String {
    quoted(k).unwrap_or_else(|| k.to_string())
}

fn strip_comment(s: &str) -> &str {
    match s.find(" #") {
        Some(i) => s[..i].trim_end(),
        None => s,
    }
}

/// Plain multi-line scalar folding: single newlines become spaces, blank lines newlines.
fn fold_plain(parts: &[&str]) -> String {
    let mut out = String::new();
    let mut pending_nl = 0;
    for p in parts {
        if p.is_empty() {
            pending_nl += 1;
            continue;
        }
        if !out.is_empty() {
            if pending_nl > 0 {
                out.push_str(&"\n".repeat(pending_nl));
            } else {
                out.push(' ');
            }
        }
        pending_nl = 0;
        out.push_str(p);
    }
    out
}

fn plain(s: &str) -> Val {
    match s {
        "true" | "True" | "TRUE" => Val::Bool(true),
        "false" | "False" | "FALSE" => Val::Bool(false),
        "" | "~" | "null" | "Null" | "NULL" => Val::Other,
        _ => match s.parse::<f64>() {
            Ok(n) if s.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')) => Val::Num(n),
            _ => Val::Str(s.to_string()),
        },
    }
}

fn quoted(s: &str) -> Option<String> {
    let q = s.chars().next()?;
    if q != '"' && q != '\'' {
        return None;
    }
    let inner = s.strip_prefix(q)?;
    let mut out = String::new();
    let mut it = inner.chars().peekable();
    while let Some(c) = it.next() {
        if c == q {
            if q == '\'' && it.peek() == Some(&'\'') {
                it.next();
                out.push('\'');
                continue;
            }
            return Some(out.split('\n').map(|l| l.trim()).collect::<Vec<_>>().join(" "));
        }
        if q == '"' && c == '\\' {
            match it.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                '0' => out.push('\0'),
                ' ' => out.push(' '),
                'u' => {
                    let h: String = (0..4).filter_map(|_| it.next()).collect();
                    out.push(char::from_u32(u32::from_str_radix(&h, 16).ok()?)?);
                }
                o => {
                    out.push('\\');
                    out.push(o);
                }
            }
            continue;
        }
        out.push(c);
    }
    None
}

/// `|`/`>` block scalars with `-`/`+` chomping.
fn block_scalar(header: &str, lines: &[&str]) -> String {
    let folded = header.starts_with('>');
    let chomp = if header.contains('-') { '-' } else if header.contains('+') { '+' } else { ' ' };
    let ind = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
    let body: Vec<String> = lines.iter().map(|l| if l.trim().is_empty() { String::new() } else { l[ind.min(l.len())..].to_string() }).collect();
    let mut text = if folded {
        let mut out = String::new();
        let mut prev_blank = true;
        for (i, l) in body.iter().enumerate() {
            if l.is_empty() {
                out.push('\n');
                prev_blank = true;
                continue;
            }
            if i > 0 && !prev_blank && !l.starts_with(' ') {
                out.push(' ');
            } else if i > 0 && !prev_blank {
                out.push('\n');
            }
            out.push_str(l);
            prev_blank = false;
        }
        out
    } else {
        body.join("\n")
    };
    match chomp {
        '-' => text.truncate(text.trim_end_matches('\n').len()),
        '+' => text.push('\n'),
        _ => {
            text.truncate(text.trim_end_matches('\n').len());
            if !text.is_empty() {
                text.push('\n');
            }
        }
    }
    text
}

/// ECMAScript `\s` / `String.prototype.trim` white space.
fn js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

pub fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;")
}

/// dsh `catalogDescription`: collapse white space, trim, cut to 497 UTF-16 units + `...`.
fn catalog_description(d: &str) -> String {
    let mut norm = String::new();
    let mut sp = false;
    for c in d.chars() {
        if js_space(c) {
            sp = true;
            continue;
        }
        if sp && !norm.is_empty() {
            norm.push(' ');
        }
        sp = false;
        norm.push(c);
    }
    if norm.encode_utf16().count() <= CATALOG_DESCRIPTION_MAX {
        return norm;
    }
    let mut units = 0;
    let mut out = String::new();
    for c in norm.chars() {
        units += c.len_utf16();
        if units > CATALOG_DESCRIPTION_MAX - 3 {
            break;
        }
        out.push(c);
    }
    out + "..."
}

/// Catalog entries `(name, description)` of the model-invocable skills.
pub fn catalog_entries(skills: &[Skill]) -> Vec<(String, String)> {
    skills.iter().filter(|s| s.model_invocable).map(|s| (s.name.clone(), catalog_description(&s.description))).collect()
}

fn entry_lines(entries: &[(String, String)]) -> Vec<String> {
    entries.iter().map(|(n, d)| format!("- `{}`: {}", n, escape_text(d))).collect()
}

/// dsh `renderCatalogMessage` (first publish) / `renderCatalogUpdate` (replacement).
pub fn catalog_message(entries: &[(String, String)], update: bool) -> String {
    let mut l: Vec<String> = vec!["<system-reminder>".into()];
    if update {
        l.push("The available skill catalog changed. This complete catalog replaces every earlier available-skills list in this session:".into());
    } else {
        l.push("A skill is a reusable set of task-specific instructions. The following skills are available in this session:".into());
    }
    l.push(String::new());
    l.push("<available_skills>".into());
    l.extend(entry_lines(entries));
    l.push("</available_skills>".into());
    l.push(String::new());
    if !update {
        l.push("If the user names a skill, or the task clearly matches a skill's description, call the `skill` tool with the exact skill name before taking task actions. Load all applicable skills, then follow their full instructions. This catalog contains summaries only; do not infer or follow a skill's instructions until it has been loaded.".into());
        l.push("A user may also invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool again for that skill.".into());
    } else if entries.is_empty() {
        l.push("No skills are currently available through the `skill` tool. Do not use names from earlier skill catalogs.".into());
        l.push("A user may still invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool for it.".into());
    } else {
        l.push("Use only names in this replacement catalog. If the user names a listed skill, or the task clearly matches its description, call the `skill` tool with the exact name before acting.".into());
        l.push("A user may also invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool again for that skill.".into());
    }
    l.push("</system-reminder>".into());
    l.join("\n")
}

/// Re-read a skill's body (frontmatter stripped, trimmed) and render dsh's `<skill_content>`.
pub fn skill_content(s: &Skill) -> Option<String> {
    let raw = String::from_utf8(std::fs::read(&s.path).ok()?).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let (_, body) = frontmatter(raw)?;
    Some(
        [
            format!("<skill_content name=\"{}\">", escape_attr(&s.name)),
            "<skill_resources>".into(),
            format!("Base directory for this skill: {}", escape_text(&s.base.to_string_lossy())),
            "Resolve relative paths mentioned by this skill against the base directory before using them. Load referenced resources only as needed.".into(),
            "</skill_resources>".into(),
            String::new(),
            "<skill_instructions>".into(),
            js_trim(body).to_string(),
            "</skill_instructions>".into(),
            "</skill_content>".into(),
        ]
        .join("\n"),
    )
}

/// The `skill` tool.
pub fn tool(cwd: &Path, name: &str) -> Result<String, String> {
    if !is_skill_name(name) {
        return Err(format!("invalid skill name \"{}\"", name));
    }
    let unknown = || format!("skill \"{}\" is unknown or no longer available", name);
    let s = discover(cwd).into_iter().find(|s| s.name == name).ok_or_else(unknown)?;
    if !s.model_invocable {
        return Err(format!("skill \"{}\" is not available for model invocation", name));
    }
    let fresh = parse_file(&s.path, &s.base).filter(|f| f.name == s.name).ok_or_else(unknown)?;
    if !fresh.model_invocable {
        return Err(format!("skill \"{}\" is not available for model invocation", name));
    }
    skill_content(&fresh).ok_or_else(unknown)
}

/// `/name` gestures in user text (dsh `SKILL_GESTURE`): white-space bounded, anywhere, deduplicated.
pub fn gestures(texts: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for t in texts {
        let cs: Vec<char> = t.chars().collect();
        let mut i = 0;
        while i < cs.len() {
            if cs[i] == '/' && (i == 0 || js_space(cs[i - 1])) {
                let mut j = i + 1;
                while j < cs.len() && (cs[j].is_ascii_lowercase() || cs[j].is_ascii_digit() || cs[j] == '-') {
                    j += 1;
                }
                let name: String = cs[i + 1..j].iter().collect();
                if (j == cs.len() || js_space(cs[j])) && is_skill_name(&name) {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_subset() {
        let (d, body) = frontmatter("---\nname: greet\ndescription: >-\n  Say hi\n  warmly.\nuser-invocable: \"no\"\nx: 'it''s'\n---\n\n# Body\n").unwrap();
        assert_eq!(d[0], ("name".into(), Val::Str("greet".into())));
        assert_eq!(d[1], ("description".into(), Val::Str("Say hi warmly.".into())));
        assert_eq!(d[2], ("user-invocable".into(), Val::Str("no".into())));
        assert_eq!(d[3], ("x".into(), Val::Str("it's".into())));
        assert_eq!(body, "\n# Body\n");
        let (d, _) = frontmatter("---\ndescription: |\n  line one\n  line two\nname: a\n---\n").unwrap();
        assert_eq!(d[0].1, Val::Str("line one\nline two\n".into()));
        assert!(frontmatter("--- \nname: a\n---\n").is_none());
    }

    #[test]
    fn gestures_match_dsh_grammar() {
        assert_eq!(gestures(&["/greet Ada", "run /a-b and /a-b now", "/usr/bin 5/8 /Foo /x. /y-"]), vec!["greet", "a-b"]);
        assert_eq!(gestures(&["please /deploy"]), vec!["deploy"]);
    }

    #[test]
    fn description_cut_and_escape() {
        let long = "x".repeat(600);
        let d = catalog_description(&long);
        assert_eq!(d.len(), 500);
        assert!(d.ends_with("..."));
        assert_eq!(catalog_description("Does A & B <fast>.\n  Second line."), "Does A & B <fast>. Second line.");
        assert_eq!(entry_lines(&[("alpha".into(), "Does A & B <fast>. Second line.".into())])[0], "- `alpha`: Does A &amp; B &lt;fast&gt;. Second line.");
    }
}
