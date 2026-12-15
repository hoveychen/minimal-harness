//! `grep_search`, gemini-cli's `RipGrepTool` (tools/ripGrep.ts) with its declaration and texts
//! (tools/grep-utils.ts `formatGrepResults`). Uses `rg` from PATH (gemini-cli ships its own);
//! without one it searches in-process with the same flags and output. Pattern validity is checked
//! with Rust's regex syntax rather than JavaScript's `new RegExp` (the declaration already says the
//! pattern is a Rust-flavored regular expression).

use crate::tools::{self, b, check_access, n, s, Ctx, Out};
use mh_core::json::Json;
use regex_lite::Regex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX: usize = 100;
const EXCLUDES: [&str; 11] = ["**/node_modules/**", "**/.git/**", "**/bower_components/**", "**/.svn/**", "**/.hg/**", "**/.vscode/**", "**/.idea/**", "**/dist/**", "**/build/**", "**/coverage/**", "**/__pycache__/**"];

#[derive(Clone, Debug)]
pub struct Match {
    pub abs: PathBuf,
    pub file: String,
    pub line_no: u64,
    pub line: String,
    pub ctx: bool,
}

struct Opts<'a> {
    pattern: &'a str,
    include: Option<&'a str>,
    exclude: Option<Regex>,
    case: bool,
    fixed: bool,
    context: Option<u64>,
    after: Option<u64>,
    before: Option<u64>,
    no_ignore: bool,
    max: usize,
    per_file: Option<u64>,
}

fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| p.is_file())
}

pub fn grep_search(ctx: &Ctx, a: &Json, abort: &AtomicBool) -> Out {
    let pattern = s(a, "pattern").unwrap_or("");
    let case = b(a, "case_sensitive").unwrap_or(false);
    let fixed = b(a, "fixed_strings").unwrap_or(false);
    if !fixed {
        if let Err(e) = Regex::new(pattern) {
            return Out::err(format!("Invalid regular expression pattern provided: {}. Error: {}", pattern, e));
        }
    }
    let exclude = match s(a, "exclude_pattern") {
        Some(p) if !p.is_empty() => match Regex::new(&format!("{}{}", if case { "" } else { "(?i)" }, p)) {
            Ok(r) => Some(r),
            Err(e) => return Out::err(format!("Invalid exclude regular expression pattern provided: {}. Error: {}", p, e)),
        },
        _ => None,
    };
    if let Some(m) = n(a, "max_matches_per_file") {
        if m < 1 {
            return Out::err("max_matches_per_file must be at least 1.");
        }
    }
    let dir_param = s(a, "dir_path").filter(|d| !d.is_empty());
    let dir = tools::realpath(&tools::resolve(&ctx.workdir, dir_param.unwrap_or(".")));
    if let Err(e) = check_access(ctx, &dir) {
        return Out::err(e);
    }
    if let Err(e) = std::fs::metadata(&dir) {
        return Out::err(if e.kind() == std::io::ErrorKind::NotFound { format!("Path does not exist: {}", dir.display()) } else { format!("Failed to access path stats for {}: {}", dir.display(), e) });
    }
    let o = Opts {
        pattern,
        include: s(a, "include_pattern").filter(|x| !x.is_empty()),
        exclude,
        case,
        fixed,
        context: n(a, "context"),
        after: n(a, "after"),
        before: n(a, "before"),
        no_ignore: b(a, "no_ignore").unwrap_or(false),
        max: n(a, "total_max_matches").map(|x| x as usize).unwrap_or(DEFAULT_MAX),
        per_file: n(a, "max_matches_per_file"),
    };
    let names_only = b(a, "names_only").unwrap_or(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(TIMEOUT_MS);
    let r = search(ctx, &o, &[dir.clone()], &dir, o.context, deadline, abort).and_then(|mut all| {
        if !o.no_ignore {
            all.retain(|m| !ctx.ig.ignored(&m.abs, false, true, true));
        }
        let count = all.iter().filter(|m| !m.ctx).count();
        if (1..=3).contains(&count) && !names_only && o.context.is_none() && o.before.is_none() && o.after.is_none() {
            let c = if count == 1 { 50 } else { 15 };
            let mut files: Vec<PathBuf> = Vec::new();
            for m in &all {
                if !files.contains(&m.abs) {
                    files.push(m.abs.clone());
                }
            }
            let mut more = search(ctx, &o, &files, &dir, Some(c), deadline, abort)?;
            if !o.no_ignore {
                more.retain(|m| !ctx.ig.ignored(&m.abs, false, true, true));
            }
            all = more;
        }
        Ok(all)
    });
    let all = match r {
        Ok(v) => v,
        Err(e) => return Out::ok(format!("Error during grep search operation: {}", e)),
    };
    Out::ok(format_results(&all, pattern, names_only, o.include, &format!("in path \"{}\"", dir_param.unwrap_or(".")), o.max))
}

fn search(ctx: &Ctx, o: &Opts, paths: &[PathBuf], base: &Path, context: Option<u64>, deadline: std::time::Instant, abort: &AtomicBool) -> Result<Vec<Match>, String> {
    match which("rg") {
        Some(rg) => search_rg(&rg, ctx, o, paths, base, context, deadline, abort),
        None => search_native(ctx, o, paths, base, context, deadline, abort),
    }
}

fn timeout_msg() -> String {
    format!("Operation timed out after {}ms. In large repositories, consider narrowing your search scope by specifying a 'dir_path' or an 'include_pattern'.", TIMEOUT_MS)
}

fn push_match(out: &mut Vec<Match>, o: &Opts, m: Match, found: &mut usize) -> bool {
    if !m.ctx {
        if let Some(x) = &o.exclude {
            if x.is_match(&m.line) {
                return true;
            }
        }
    }
    let is_match = !m.ctx;
    out.push(m);
    if is_match {
        *found += 1;
    }
    *found < o.max
}

#[allow(clippy::too_many_arguments)]
fn search_rg(rg: &Path, ctx: &Ctx, o: &Opts, paths: &[PathBuf], base: &Path, context: Option<u64>, deadline: std::time::Instant, abort: &AtomicBool) -> Result<Vec<Match>, String> {
    let mut args: Vec<String> = vec!["--json".into()];
    if !o.case {
        args.push("--ignore-case".into());
    }
    if o.fixed {
        args.push("--fixed-strings".into());
    }
    args.extend(["--regexp".into(), o.pattern.into()]);
    for (flag, v) in [("--context", context), ("--after-context", o.after), ("--before-context", o.before)] {
        if let Some(v) = v.filter(|&v| v > 0) {
            args.extend([flag.into(), v.to_string()]);
        }
    }
    if o.no_ignore {
        args.push("--no-ignore".into());
    }
    if let Some(m) = o.per_file {
        args.extend(["--max-count".into(), m.to_string()]);
    }
    if let Some(i) = o.include {
        args.extend(["--glob".into(), i.into()]);
    }
    if !o.no_ignore {
        for e in EXCLUDES.iter().chain(["*.log", "*.tmp"].iter()) {
            args.extend(["--glob".into(), format!("!{}", e)]);
        }
        let gi = ctx.workdir.join(".geminiignore");
        if gi.is_file() {
            args.extend(["--ignore-file".into(), gi.display().to_string()]);
        }
    }
    args.extend(["--threads".into(), "4".into()]);
    args.extend(paths.iter().map(|p| p.display().to_string()));
    let mut child = std::process::Command::new(rg).args(&args).current_dir(&ctx.workdir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for l in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let mut out = Vec::new();
    let mut found = 0;
    loop {
        if abort.load(Ordering::Relaxed) || std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(timeout_msg());
        }
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(line) => {
                if let Some(m) = parse_rg(&line, base) {
                    if !push_match(&mut out, o, m, &mut found) {
                        let _ = child.kill();
                        break;
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    if let Some(c) = st.code() {
        if c > 1 && out.is_empty() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut err);
            }
            return Err(format!("ripgrep exited with code {}: {}", c, err.trim()));
        }
    }
    Ok(out)
}

fn parse_rg(line: &str, base: &Path) -> Option<Match> {
    let j = Json::parse(line).ok()?;
    let ty = j.str("type")?;
    if ty != "match" && ty != "context" {
        return None;
    }
    let d = j.get("data")?;
    let p = d.get("path")?.str("text")?;
    let abs = PathBuf::from(p);
    let abs = if abs.is_absolute() { abs } else { base.join(abs) };
    if !abs.starts_with(base) && abs != base {
        return None;
    }
    let rel = tools::rel_slash(base, &abs);
    let file = if rel.is_empty() || abs == base { abs.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() } else { rel };
    let text = d.get("lines")?.str("text")?;
    Some(Match { abs, file, line_no: d.num("line_number")? as u64, line: text.trim_end().into(), ctx: ty == "context" })
}

#[allow(clippy::too_many_arguments)]
fn search_native(ctx: &Ctx, o: &Opts, paths: &[PathBuf], base: &Path, context: Option<u64>, deadline: std::time::Instant, abort: &AtomicBool) -> Result<Vec<Match>, String> {
    let pat = if o.fixed { regex_lite::escape(o.pattern) } else { o.pattern.to_string() };
    let re = Regex::new(&format!("{}{}", if o.case { "" } else { "(?i)" }, pat)).map_err(|e| e.to_string())?;
    let include = match o.include {
        Some(g) => Some(mh_tools::walk::Matcher::new(g)?),
        None => None,
    };
    let excl: Vec<mh_tools::walk::Matcher> = EXCLUDES.iter().chain(["*.log", "*.tmp"].iter()).filter_map(|g| mh_tools::walk::Matcher::new(g).ok()).collect();
    let (bc, ac) = (o.before.or(context).unwrap_or(0) as usize, o.after.or(context).unwrap_or(0) as usize);
    let mut out = Vec::new();
    let mut found = 0;
    let mut stop = false;
    let mut scan = |p: &Path, rel: &str| -> bool {
        if abort.load(Ordering::Relaxed) || std::time::Instant::now() > deadline {
            stop = true;
            return false;
        }
        if let Some(i) = &include {
            if !i.is_match(rel) {
                return true;
            }
        }
        if !o.no_ignore && (excl.iter().any(|m| m.is_match(rel) || m.is_match(&format!("{}/x", rel))) || ctx.ig.ignored(p, false, true, true)) {
            return true;
        }
        let Ok(bytes) = std::fs::read(p) else { return true };
        if bytes[..bytes.len().min(8192)].contains(&0) {
            return true;
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if text.ends_with('\n') {
            lines.pop();
        }
        let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| re.is_match(l)).map(|(i, _)| i).take(o.per_file.map(|x| x as usize).unwrap_or(usize::MAX)).collect();
        let mut shown = std::collections::BTreeMap::new();
        for &h in &hits {
            for k in h.saturating_sub(bc)..=(h + ac).min(lines.len().saturating_sub(1)) {
                shown.entry(k).or_insert(false);
            }
            shown.insert(h, true);
        }
        let abs = p.to_path_buf();
        let rel_b = tools::rel_slash(base, p);
        let file = if rel_b.is_empty() { p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() } else { rel_b };
        for (k, is_hit) in shown {
            let m = Match { abs: abs.clone(), file: file.clone(), line_no: k as u64 + 1, line: lines[k].trim_end().into(), ctx: !is_hit };
            if !push_match(&mut out, o, m, &mut found) {
                return false;
            }
        }
        true
    };
    'outer: for p in paths {
        if p.is_file() {
            let rel = tools::rel_slash(base, p);
            if !scan(p, &rel) {
                break;
            }
            continue;
        }
        let mut cont = true;
        tools::walk_files(p, &|_, _| false, &mut |fp, _, _| {
            let rel = tools::rel_slash(base, fp);
            cont = scan(fp, &rel);
            cont
        });
        if !cont {
            break 'outer;
        }
    }
    if stop {
        return Err(timeout_msg());
    }
    Ok(out)
}

/// grep-utils.ts `formatGrepResults` (files in first-match order, lines ascending).
pub fn format_results(all: &[Match], pattern: &str, names_only: bool, include: Option<&str>, loc: &str, max: usize) -> String {
    let filter = include.map(|i| format!(" (filter: \"{}\")", i)).unwrap_or_default();
    if all.is_empty() {
        return format!("No matches found for pattern \"{}\" {}{}.", pattern, loc, filter);
    }
    let mut files: Vec<(String, Vec<&Match>)> = Vec::new();
    for m in all {
        match files.iter_mut().find(|f| f.0 == m.file) {
            Some(f) => f.1.push(m),
            None => files.push((m.file.clone(), vec![m])),
        }
    }
    for f in &mut files {
        f.1.sort_by_key(|m| m.line_no);
    }
    let count = all.iter().filter(|m| !m.ctx).count();
    let limited = if count >= max { format!(" (results limited to {} matches for performance)", max) } else { String::new() };
    if names_only {
        let mut names: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
        names.sort();
        return format!("Found {} files with matches for pattern \"{}\" {}{}{}:\n{}", names.len(), pattern, loc, filter, limited, names.join("\n")).trim().to_string();
    }
    let mut s = format!("Found {} {} for pattern \"{}\" {}{}{}:\n---\n", count, if count == 1 { "match" } else { "matches" }, pattern, loc, filter, limited);
    for (f, ms) in &files {
        s.push_str(&format!("File: {}\n", f));
        for m in ms {
            let mut l = m.line.trim_end().to_string();
            if l.chars().count() > 2000 {
                l = format!("{}... [truncated]", l.chars().take(2000).collect::<String>());
            }
            s.push_str(&format!("L{}{} {}\n", m.line_no, if m.ctx { '-' } else { ':' }, l));
        }
        s.push_str("---\n");
    }
    s.trim().to_string()
}
