//! The session context and the environment facts gemini-cli derives from the filesystem:
//!
//! - `session_context` — `getEnvironmentContext` (`utils/environmentContext.ts`): date, platform,
//!   project temp dir, workspace directory tree (`utils/getFolderStructure.ts`) and the project
//!   GEMINI.md files (`config.getSessionMemory()` → `<loaded_context><project_context>`).
//! - `project_temp_dir` — `Storage.getProjectTempDir()`: `~/.gemini/tmp/<slug>`, the slug from
//!   `~/.gemini/projects.json` or `ProjectRegistry.slugify(basename)` (we read the registry and the
//!   `.project_root` ownership markers but never write them).
//! - `Ignore` — `FileDiscoveryService`: `.gitignore` files (nested, plus `.git/info/exclude`, only
//!   inside a git repository; `.git` always) and the root `.geminiignore`.
//! - `locale_cmp` — an approximation of Node's ICU `String.prototype.localeCompare` (root collation).

use regex_lite::Regex;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// `tokenLimit` default: gemini-cli treats every Gemini model as 1,048,576 tokens.
pub const MAX_ITEMS: usize = 200;

pub fn is_git_repository(dir: &Path) -> bool {
    find_git_root(dir).is_some()
}

/// `findProjectRoot(dir, ['.git'])`: the nearest ancestor (or self) containing `.git`.
pub fn find_git_root(dir: &Path) -> Option<PathBuf> {
    let mut d = Some(dir);
    while let Some(x) = d {
        if x.join(".git").exists() {
            return Some(x.to_path_buf());
        }
        d = x.parent();
    }
    None
}

pub fn read_memory_file(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

/// `ProjectRegistry.slugify`.
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' };
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    let t = out.trim_matches('-');
    if t.is_empty() { "project".into() } else { t.into() }
}

/// `Storage.getProjectTempDir()`: `<gemini_home>/tmp/<short id>`.
pub fn project_temp_dir(workdir: &Path, gemini_home: &Path) -> PathBuf {
    let tmp = gemini_home.join("tmp");
    let key = workdir.to_string_lossy().to_string();
    // The registry gemini-cli maintains: {"projects": {"<abs path>": "<slug>"}}.
    if let Ok(s) = std::fs::read_to_string(gemini_home.join("projects.json")) {
        if let Ok(j) = mh_core::json::Json::parse(&s) {
            if let Some(slug) = j.get("projects").and_then(|p| p.str(&key)) {
                return tmp.join(slug);
            }
        }
    }
    let base = workdir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let slug = slugify(&base);
    for n in 0..1000 {
        let cand = if n == 0 { slug.clone() } else { format!("{}-{}", slug, n) };
        match std::fs::read_to_string(tmp.join(&cand).join(".project_root")) {
            Ok(owner) if owner.trim() != key => continue,
            _ => return tmp.join(cand),
        }
    }
    tmp.join(slug)
}

// ---------------------------------------------------------------------------------------------
// Ignore rules (FileDiscoveryService / GitIgnoreParser, simplified)

struct Rule {
    re: Regex,
    neg: bool,
    dir_only: bool,
    /// Matched against the basename (pattern without '/') or the path relative to `base`.
    basename: bool,
    base: String,
}

pub struct Ignore {
    root: PathBuf,
    git: bool,
    /// Rules per directory (relative path, "" = root) from its `.gitignore`.
    cache: std::cell::RefCell<HashMap<String, std::rc::Rc<Vec<Rule>>>>,
    global: Vec<Rule>,
    gemini: Vec<Rule>,
}

fn parse_rules(text: &str, base: &str) -> Vec<Rule> {
    let mut v = Vec::new();
    for line in text.split(['\n', '\r']) {
        let mut p = line.trim_start();
        if p.is_empty() || p.starts_with('#') {
            continue;
        }
        let p_owned = p.trim_end().to_string();
        p = &p_owned;
        let neg = p.starts_with('!');
        if neg {
            p = &p[1..];
        }
        let dir_only = p.ends_with('/');
        let p = p.trim_end_matches('/');
        let anchored = p.starts_with('/') || p.contains('/');
        let p = p.trim_start_matches('/');
        if p.is_empty() {
            continue;
        }
        if let Ok(re) = mh_tools::walk::glob_regex(p) {
            v.push(Rule { re, neg, dir_only, basename: !anchored, base: base.to_string() });
        }
    }
    v
}

impl Ignore {
    pub fn new(root: &Path) -> Ignore {
        let git = is_git_repository(root);
        let global = if git { std::fs::read_to_string(root.join(".git/info/exclude")).map(|t| parse_rules(&t, "")).unwrap_or_default() } else { Vec::new() };
        let gemini = std::fs::read_to_string(root.join(".geminiignore")).map(|t| parse_rules(&t, "")).unwrap_or_default();
        Ignore { root: root.to_path_buf(), git, cache: Default::default(), global, gemini }
    }

    fn dir_rules(&self, rel_dir: &str) -> std::rc::Rc<Vec<Rule>> {
        if let Some(r) = self.cache.borrow().get(rel_dir) {
            return r.clone();
        }
        let p = if rel_dir.is_empty() { self.root.join(".gitignore") } else { self.root.join(rel_dir).join(".gitignore") };
        let r = std::rc::Rc::new(std::fs::read_to_string(p).map(|t| parse_rules(&t, rel_dir)).unwrap_or_default());
        self.cache.borrow_mut().insert(rel_dir.to_string(), r.clone());
        r
    }

    fn apply(rules: &[Rule], rel: &str, is_dir: bool, state: &mut bool) {
        for r in rules {
            if r.dir_only && !is_dir {
                continue;
            }
            let sub = if r.base.is_empty() {
                rel
            } else if let Some(s) = rel.strip_prefix(&r.base).and_then(|s| s.strip_prefix('/')) {
                s
            } else {
                continue;
            };
            let target = if r.basename { sub.rsplit('/').next().unwrap_or(sub) } else { sub };
            if r.re.is_match(target) {
                *state = !r.neg;
            }
        }
    }

    /// One path (relative, '/'-separated) by itself, without its ancestors.
    fn own(&self, rel: &str, is_dir: bool, git: bool, gemini: bool) -> bool {
        let mut st = false;
        if git && self.git {
            if rel == ".git" || rel.ends_with("/.git") {
                return true;
            }
            Self::apply(&self.global, rel, is_dir, &mut st);
            let mut dir = String::new();
            Self::apply(&self.dir_rules(""), rel, is_dir, &mut st);
            let comps: Vec<&str> = rel.split('/').collect();
            for c in &comps[..comps.len().saturating_sub(1)] {
                if !dir.is_empty() {
                    dir.push('/');
                }
                dir.push_str(c);
                Self::apply(&self.dir_rules(&dir), rel, is_dir, &mut st);
            }
        }
        if gemini {
            Self::apply(&self.gemini, rel, is_dir, &mut st);
        }
        st
    }

    /// Whether `abs` (inside the root) is ignored: it or one of its ancestor directories.
    pub fn ignored(&self, abs: &Path, is_dir: bool, git: bool, gemini: bool) -> bool {
        let rel = match abs.strip_prefix(&self.root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => return false,
        };
        if rel.is_empty() {
            return false;
        }
        let comps: Vec<&str> = rel.split('/').collect();
        let mut acc = String::new();
        for (i, c) in comps.iter().enumerate() {
            if i > 0 {
                acc.push('/');
            }
            acc.push_str(c);
            let last = i + 1 == comps.len();
            if self.own(&acc, if last { is_dir } else { true }, git, gemini) {
                return true;
            }
        }
        false
    }
}

// ---------------------------------------------------------------------------------------------
// ICU-like collation (Node's default `localeCompare`)

const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

fn fold(c: char) -> (char, u8) {
    // base letter + accent rank for the common Latin-1 accented letters
    let (b, a) = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => ('a', 1),
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => ('A', 1),
        'è' | 'é' | 'ê' | 'ë' => ('e', 1),
        'È' | 'É' | 'Ê' | 'Ë' => ('E', 1),
        'ì' | 'í' | 'î' | 'ï' => ('i', 1),
        'Ì' | 'Í' | 'Î' | 'Ï' => ('I', 1),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => ('o', 1),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' => ('O', 1),
        'ù' | 'ú' | 'û' | 'ü' => ('u', 1),
        'Ù' | 'Ú' | 'Û' | 'Ü' => ('U', 1),
        'ç' => ('c', 1),
        'Ç' => ('C', 1),
        'ñ' => ('n', 1),
        'Ñ' => ('N', 1),
        _ => (c, 0),
    };
    (b, a)
}

fn primary(c: char) -> (u8, u32) {
    let (b, _) = fold(c);
    if b.is_whitespace() {
        (0, b as u32)
    } else if let Some(i) = PUNCT.find(b) {
        (1, i as u32)
    } else if b.is_ascii_digit() {
        (3, b as u32)
    } else if b.is_alphabetic() {
        (4, b.to_lowercase().next().unwrap_or(b) as u32)
    } else {
        (2, b as u32)
    }
}

pub fn locale_cmp(a: &str, b: &str) -> Ordering {
    let pa: Vec<_> = a.chars().map(primary).collect();
    let pb: Vec<_> = b.chars().map(primary).collect();
    pa.cmp(&pb)
        .then_with(|| a.chars().map(|c| fold(c).1).cmp(b.chars().map(|c| fold(c).1)))
        .then_with(|| a.chars().map(|c| c.is_uppercase()).cmp(b.chars().map(|c| c.is_uppercase())))
        .then_with(|| a.cmp(b))
}

// ---------------------------------------------------------------------------------------------
// Folder structure (getFolderStructure)

struct Node {
    name: String,
    files: Vec<String>,
    subs: Vec<usize>,
    ignored: bool,
    more_files: bool,
    more_subs: bool,
}

pub fn folder_structure(root: &Path, ig: &Ignore) -> String {
    const IGNORED: [&str; 4] = ["node_modules", ".git", "dist", "__pycache__"];
    let mut nodes = vec![Node { name: String::new(), files: vec![], subs: vec![], ignored: false, more_files: false, more_subs: false }];
    let mut queue = std::collections::VecDeque::from([(0usize, root.to_path_buf())]);
    let mut count = 0;
    while let Some((ni, dir)) = queue.pop_front() {
        if count >= MAX_ITEMS {
            continue;
        }
        let mut ents: Vec<(String, bool, bool)> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd
                .flatten()
                .map(|e| {
                    let ft = e.file_type().ok();
                    (e.file_name().to_string_lossy().to_string(), ft.map(|t| t.is_file()).unwrap_or(false), ft.map(|t| t.is_dir()).unwrap_or(false))
                })
                .collect(),
            Err(_) => {
                if ni == 0 {
                    return format!("Error: Could not read directory \"{}\". Check path and permissions.", root.display());
                }
                continue;
            }
        };
        ents.sort_by(|a, b| locale_cmp(&a.0, &b.0));
        let mut files = Vec::new();
        for (name, is_file, _) in &ents {
            if !is_file {
                continue;
            }
            if count >= MAX_ITEMS {
                nodes[ni].more_files = true;
                break;
            }
            if ig.ignored(&dir.join(name), false, true, true) {
                continue;
            }
            files.push(name.clone());
            count += 1;
        }
        nodes[ni].files = files;
        for (name, _, is_dir) in &ents {
            if !is_dir {
                continue;
            }
            if count >= MAX_ITEMS {
                nodes[ni].more_subs = true;
                break;
            }
            let p = dir.join(name);
            let ignored = IGNORED.contains(&name.as_str()) || ig.ignored(&p, true, true, true);
            let idx = nodes.len();
            nodes.push(Node { name: name.clone(), files: vec![], subs: vec![], ignored, more_files: false, more_subs: false });
            nodes[ni].subs.push(idx);
            count += 1;
            if !ignored {
                queue.push_back((idx, p));
            }
        }
    }
    let mut lines = Vec::new();
    format_node(&nodes, 0, "", true, true, &mut lines);
    let truncated = nodes.iter().any(|n| n.more_files || n.more_subs || n.ignored);
    let mut summary = format!("Showing up to {} items (files + folders).", MAX_ITEMS);
    if truncated {
        summary.push_str(&format!(" Folders or files indicated with ... contain more items not shown, were ignored, or the display limit ({} items) was reached.", MAX_ITEMS));
    }
    format!("{}\n\n{}{}\n{}", summary, root.display(), std::path::MAIN_SEPARATOR, lines.join("\n"))
}

fn format_node(nodes: &[Node], i: usize, indent: &str, last: bool, is_root: bool, out: &mut Vec<String>) {
    let n = &nodes[i];
    let conn = if last { "└───" } else { "├───" };
    if !is_root || n.ignored {
        out.push(format!("{}{}{}{}{}", indent, conn, n.name, std::path::MAIN_SEPARATOR, if n.ignored { "..." } else { "" }));
    }
    let child_indent = if is_root { String::new() } else { format!("{}{}", indent, if last { "    " } else { "│   " }) };
    let nf = n.files.len();
    for (k, f) in n.files.iter().enumerate() {
        let l = k == nf - 1 && n.subs.is_empty() && !n.more_subs;
        out.push(format!("{}{}{}", child_indent, if l { "└───" } else { "├───" }, f));
    }
    if n.more_files {
        let l = n.subs.is_empty() && !n.more_subs;
        out.push(format!("{}{}...", child_indent, if l { "└───" } else { "├───" }));
    }
    let ns = n.subs.len();
    for (k, &s) in n.subs.iter().enumerate() {
        format_node(nodes, s, &child_indent, k == ns - 1 && !n.more_subs, false, out);
    }
    if n.more_subs {
        out.push(format!("{}└───...", child_indent));
    }
}

// ---------------------------------------------------------------------------------------------
// Project memory (GEMINI.md) and the session context

/// `getEnvironmentMemoryPaths([workdir])`: GEMINI.md from the workdir up to its git root (or just
/// the workdir), sorted. Stops at `~/.gemini` (the global file goes to the system prompt).
pub fn project_memory_paths(workdir: &Path, gemini_home: &Path) -> Vec<PathBuf> {
    let ceiling = find_git_root(workdir).unwrap_or_else(|| workdir.to_path_buf());
    let mut v = Vec::new();
    let mut d = workdir.to_path_buf();
    loop {
        if d == gemini_home {
            break;
        }
        let p = d.join("GEMINI.md");
        if p.is_file() {
            v.push(p);
        }
        if d == ceiling {
            break;
        }
        match d.parent() {
            Some(p) => d = p.to_path_buf(),
            None => break,
        }
    }
    v.sort();
    v.dedup();
    v
}

/// `concatenateInstructions`.
pub fn concatenate(files: &[(PathBuf, String)]) -> String {
    files
        .iter()
        .filter_map(|(p, c)| {
            let t = c.trim();
            if t.is_empty() {
                None
            } else {
                Some(format!("--- Context from: {} ---\n{}\n--- End of Context from: {} ---", p.display(), t, p.display()))
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `Today's date is ...`: `toLocaleDateString(undefined, {weekday, year, month, day: long})` in
/// en-US (the host locale is not consulted).
pub fn today() -> String {
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let (y, m, d, wd) = local_date();
    format!("{}, {} {}, {}", DAYS[wd as usize % 7], MONTHS[(m as usize + 11) % 12], d, y)
}

#[cfg(unix)]
fn local_date() -> (i64, u32, u32, u32) {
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
    let t = (mh_core::util::now_ms() / 1000) as i64;
    let mut tm: Tm = unsafe { std::mem::zeroed() };
    if unsafe { localtime_r(&t, &mut tm) }.is_null() {
        return utc_date(t);
    }
    (tm.year as i64 + 1900, tm.mon as u32 + 1, tm.mday as u32, tm.wday as u32)
}

#[cfg(not(unix))]
fn local_date() -> (i64, u32, u32, u32) {
    utc_date((mh_core::util::now_ms() / 1000) as i64)
}

#[allow(dead_code)]
fn utc_date(t: i64) -> (i64, u32, u32, u32) {
    let days = t.div_euclid(86400);
    let wd = (days + 4).rem_euclid(7) as u32;
    // civil_from_days (H. Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, wd)
}

pub fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        o => o,
    }
}

/// The project memory files loaded into the session context (for JIT de-duplication).
pub fn project_memory(workdir: &Path, gemini_home: &Path) -> Vec<(PathBuf, String)> {
    project_memory_paths(workdir, gemini_home).into_iter().filter_map(|p| read_memory_file(&p).map(|c| (p, c))).collect()
}

/// `getEnvironmentContext` + `getInitialChatHistory`: the first user part of a session.
pub fn session_context(workdir: &Path, gemini_home: &Path) -> String {
    let ig = Ignore::new(workdir);
    let tree = folder_structure(workdir, &ig);
    let dir_ctx = format!("- **Workspace Directories:**\n  - {}\n- **Directory Structure:**\n\n{}", workdir.display(), tree);
    let mem = concatenate(&project_memory(workdir, gemini_home));
    let env_mem = if mem.trim().is_empty() { String::new() } else { format!("\n<loaded_context>\n<project_context>\n{}\n</project_context>\n</loaded_context>", mem.trim()) };
    let s = format!(
        "\n<session_context>\nThis is the Gemini CLI. We are setting up the context for our chat.\nToday's date is {} (formatted according to the user's locale).\nMy operating system is: {}\nThe project's temporary directory is: {}\n{}\n\n{}\n</session_context>",
        today(),
        platform(),
        project_temp_dir(workdir, gemini_home).display(),
        dir_ctx,
        env_mem
    );
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collation_matches_node() {
        let mut v = vec!["Zed", "é", "e", "b", "a", "9", "10", ".dot", "_x"];
        v.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(v, ["_x", ".dot", "10", "9", "a", "b", "e", "é", "Zed"]);
        let mut v = vec!["code.py", "Case.TXT", "bin.dat", "big.txt", ".gitignore"];
        v.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(v, [".gitignore", "big.txt", "bin.dat", "Case.TXT", "code.py"]);
        assert_eq!(locale_cmp("adir", "Dir"), Ordering::Less);
    }

    #[test]
    fn slugs_and_dates() {
        assert_eq!(slugify("My Project_1"), "my-project-1");
        assert_eq!(slugify("###"), "project");
        assert_eq!(utc_date(1797322858), (2026, 12, 15, 2));
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mhg-ctx-{}-{}", tag, mh_core::util::rand64()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    #[test]
    fn session_context_matches_gemini_cli_cap5() {
        // cap5: git repo with GEMINI.md, hello.txt, src/a.rs
        let root = tmpdir("cap5");
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("GEMINI.md"), "# Proj\nAlways run make test.\n").unwrap();
        std::fs::write(ws.join("hello.txt"), "hello world\n").unwrap();
        std::fs::write(ws.join("src/a.rs"), "fn main() {}\n").unwrap();
        let home = root.join("home/.gemini");
        let got = session_context(&ws, &home);
        let want = format!("<session_context>\nThis is the Gemini CLI. We are setting up the context for our chat.\nToday's date is {} (formatted according to the user's locale).\nMy operating system is: {}\nThe project's temporary directory is: {r}/home/.gemini/tmp/ws\n- **Workspace Directories:**\n  - {r}/ws\n- **Directory Structure:**\n\nShowing up to 200 items (files + folders). Folders or files indicated with ... contain more items not shown, were ignored, or the display limit (200 items) was reached.\n\n{r}/ws/\n├───GEMINI.md\n├───hello.txt\n├───.git/...\n└───src/\n    └───a.rs\n\n\n<loaded_context>\n<project_context>\n--- Context from: {r}/ws/GEMINI.md ---\n# Proj\nAlways run make test.\n--- End of Context from: {r}/ws/GEMINI.md ---\n</project_context>\n</loaded_context>\n</session_context>", today(), platform(), r = root.display());
        assert_eq!(got, want);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn gitignore_rules() {
        let ws = tmpdir("ig");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join("build")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::write(ws.join(".gitignore"), "build/\nignored.txt\n*.log\n!keep.log\n").unwrap();
        std::fs::write(ws.join("sub/.gitignore"), "local.txt\n").unwrap();
        let ig = Ignore::new(&ws);
        assert!(ig.ignored(&ws.join("build"), true, true, true));
        assert!(!ig.ignored(&ws.join("build"), false, true, true));
        assert!(ig.ignored(&ws.join("build/x.txt"), false, true, true));
        assert!(ig.ignored(&ws.join("ignored.txt"), false, true, true));
        assert!(ig.ignored(&ws.join("a/b.log"), false, true, true));
        assert!(!ig.ignored(&ws.join("keep.log"), false, true, true));
        assert!(ig.ignored(&ws.join("sub/local.txt"), false, true, true));
        assert!(!ig.ignored(&ws.join("local.txt"), false, true, true));
        assert!(ig.ignored(&ws.join(".git"), true, true, true));
        assert!(!ig.ignored(&ws.join("ignored.txt"), false, false, true));
        let _ = std::fs::remove_dir_all(ws);
    }
}
