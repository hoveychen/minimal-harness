//! glob / grep without ripgrep: same output layout and caps as dsh-tool-fs-search.

use crate::walk::{walk, Matcher};
use crate::Ctx;
use mh_core::json::Json;
use regex_lite::Regex;
use std::path::{Path, PathBuf};

const GLOB_MAX: usize = 100;
const GREP_MAX: usize = 250;
const LINE_MAX_BYTES: usize = 2000;
const WALK_CAP: usize = 2_000_000;
const VCS: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

fn search_root(ctx: &Ctx, args: &Json, tool: &str) -> Result<PathBuf, String> {
    match args.get("path") {
        None => Ok(ctx.cwd()),
        Some(Json::Str(s)) if !s.is_empty() => {
            let p = ctx.resolve(s);
            if !p.exists() {
                return Err(format!("{} search failed (exit 2): {}: No such file or directory (os error 2)", tool, s));
            }
            Ok(p)
        }
        _ => Err("path must be a non-empty string when given".into()),
    }
}

fn in_vcs(rel: &str) -> bool {
    rel.split('/').any(|seg| VCS.contains(&seg))
}

pub fn glob(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let pattern = match args.str("pattern") {
        Some(p) if !p.is_empty() => p,
        _ => return Err("pattern must be a non-empty string".into()),
    };
    let root = search_root(ctx, args, "glob")?;
    let m = Matcher::new(pattern).map_err(|e| format!("glob pattern rejected by ripgrep: error parsing glob: {}", e))?;
    let mut hits = Vec::new();
    walk(&root, true, WALK_CAP, &mut |e| {
        if !in_vcs(&e.rel) && m.is_match(&e.rel) {
            hits.push((e.mtime, e.path));
        }
        true
    });
    // ripgrep --sort=modified: ascending (oldest first), ties by path
    hits.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let paths: Vec<String> = hits.into_iter().map(|(_, p)| ctx.rel(&p)).collect();
    if paths.is_empty() {
        return Ok("No files found".into());
    }
    if paths.len() <= GLOB_MAX {
        return Ok(paths.join("\n"));
    }
    let recovery = match ctx.spill("glob-results.txt", &paths.join("\n")) {
        Some(p) => format!("Full sorted result stored at: {}. Use read with offset/limit, or grep this path to search within it.", p),
        None => "The complete result could not be saved; narrow pattern or path to see more.".into(),
    };
    Ok(format!("{}\n\n(Showing {} of {} paths. {})", paths[..GLOB_MAX].join("\n"), GLOB_MAX, paths.len(), recovery))
}

/// Minimal .gitignore support (root file only): simple name/glob lines, `dir/` lines, no negation.
fn gitignore(root: &Path) -> Vec<Matcher> {
    let mut v = Vec::new();
    let mut dir = Some(root);
    while let Some(d) = dir {
        if let Ok(s) = std::fs::read_to_string(d.join(".gitignore")) {
            for l in s.lines() {
                let l = l.trim();
                if l.is_empty() || l.starts_with('#') || l.starts_with('!') {
                    continue;
                }
                let l = l.trim_start_matches('/').trim_end_matches('/');
                if let Ok(m) = Matcher::new(l) {
                    v.push(m);
                }
            }
        }
        if d.join(".git").exists() {
            break;
        }
        dir = d.parent();
    }
    v
}

pub fn grep(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let pattern = match args.str("pattern") {
        Some(p) if !p.is_empty() => p,
        _ => return Err("pattern must be a non-empty string".into()),
    };
    let include = match args.get("include") {
        None => None,
        Some(Json::Str(s)) if !s.is_empty() => {
            if s.starts_with('!') {
                return Err("include must be a positive glob filter; negated patterns (\"!…\") are not supported".into());
            }
            if s.contains(',') && !s.contains('{') {
                return Err("include must be one glob, not a comma-separated list (use {a,b} alternation instead)".into());
            }
            Some(Matcher::new(s).map_err(|e| format!("grep pattern rejected by ripgrep: error parsing glob: {}", e))?)
        }
        _ => return Err("include must be a non-empty glob when given".into()),
    };
    let re = Regex::new(pattern).map_err(|e| format!("grep pattern rejected by ripgrep: regex parse error: {}", e))?;
    let root = search_root(ctx, args, "grep")?;
    let ignores = gitignore(&ctx.cwd());
    let mut matches: Vec<(String, usize, String)> = Vec::new();
    let mut scan = |path: &Path, rel_for_filter: &str| {
        if let Some(inc) = &include {
            if !inc.is_match(rel_for_filter) {
                return;
            }
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => return,
        };
        if bytes[..bytes.len().min(8192)].contains(&0) {
            return;
        }
        let disp = ctx.rel(path);
        for (i, raw) in bytes.split(|&b| b == b'\n').enumerate() {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let line = match std::str::from_utf8(raw) {
                Ok(s) => s,
                Err(_) => {
                    let lossy = String::from_utf8_lossy(raw);
                    if re.is_match(&lossy) {
                        matches.push((disp.clone(), i + 1, "(line is not valid UTF-8)".into()));
                    }
                    continue;
                }
            };
            if re.is_match(line) {
                let shown = if line.len() > LINE_MAX_BYTES {
                    let mut cut = LINE_MAX_BYTES;
                    while !line.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    format!("{} (line truncated)", &line[..cut])
                } else {
                    line.to_string()
                };
                matches.push((disp.clone(), i + 1, shown));
            }
        }
    };
    if root.is_file() {
        let name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        scan(&root, &name);
    } else {
        let mut files = Vec::new();
        walk(&root, true, WALK_CAP, &mut |e| {
            let hidden = e.rel.split('/').any(|s| s.starts_with('.'));
            let rel_ws = ctx.rel(&e.path);
            let ignored = ignores.iter().any(|m| {
                let mut acc = String::new();
                rel_ws.split('/').any(|seg| {
                    if !acc.is_empty() {
                        acc.push('/');
                    }
                    acc.push_str(seg);
                    m.is_match(&acc)
                })
            });
            if !hidden && !ignored {
                files.push((e.path, e.rel));
            }
            true
        });
        for (p, rel) in files {
            scan(&p, &rel);
        }
    }
    if matches.is_empty() {
        return Ok("No matches found".into());
    }
    let seen = matches.len();
    let fmt = |ms: &[(String, usize, String)]| {
        let mut sections: Vec<String> = Vec::new();
        let mut cur: Option<&str> = None;
        for (p, n, l) in ms {
            if cur != Some(p.as_str()) {
                sections.push(p.clone());
                cur = Some(p.as_str());
            } else {
                // same file continues
            }
            let last = sections.last_mut().unwrap();
            last.push_str(&format!("\nLine {}: {}", n, l));
        }
        sections.join("\n\n")
    };
    let noun = |n: usize| if n == 1 { "match" } else { "matches" };
    if seen <= GREP_MAX {
        return Ok(format!("Found {} {}\n\n{}", seen, noun(seen), fmt(&matches)));
    }
    let full = format!("Found {} {}\n\n{}", seen, noun(seen), fmt(&matches));
    let recovery = match ctx.spill("grep-results.txt", &full) {
        Some(p) => format!("Full grep result stored at: {}. Use read with offset/limit, or grep this path to search within it.", p),
        None => "The complete result could not be saved; narrow pattern, path, or include to see more.".into(),
    };
    Ok(format!("Found {} of {} matches\n\n{}\n\n({})", GREP_MAX, seen, fmt(&matches[..GREP_MAX]), recovery))
}
