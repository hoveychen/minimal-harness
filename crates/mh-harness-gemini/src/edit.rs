//! `replace` (gemini-cli `EditTool`, tools/edit.ts): exact → flexible → regex → fuzzy matching,
//! trailing-newline preservation, CRLF round trip, basename path correction, the omission
//! placeholder check and the ±5-line diff snippet (tools/diff-utils.ts). The LLM edit fixer is off by
//! default upstream (`tools.disableLLMCorrection`), so it is not reproduced.

use crate::tools::{self, check_access, jit_context, s, Ctx, Out};
use mh_core::json::Json;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------------------------
// Omission placeholders (tools/omissionPlaceholderDetector.ts)

const OMITTED: [&str; 7] = ["rest of", "rest of method", "rest of methods", "rest of code", "unchanged code", "unchanged method", "unchanged methods"];

fn placeholder(line: &str) -> Option<String> {
    let mut t = line.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(r) = t.strip_prefix("//") {
        t = r.trim();
    }
    if t.starts_with('(') && t.ends_with(')') && t.len() >= 2 {
        t = t[1..t.len() - 1].trim();
    }
    let at = t.find("...")?;
    let prefix = t[..at].trim().to_lowercase();
    let suffix = t[at + 3..].trim();
    let prefix = prefix.split([' ', '\t', '\n', '\r']).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
    if !OMITTED.contains(&prefix.as_str()) {
        return None;
    }
    if !suffix.is_empty() && !suffix.chars().all(|c| c == '.') {
        return None;
    }
    Some(format!("{} ...", prefix))
}

pub fn placeholders(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n").split('\n').filter_map(placeholder).collect()
}

pub fn has_omission(text: &str) -> bool {
    !placeholders(text).is_empty()
}

// ---------------------------------------------------------------------------------------------
// Matching strategies

fn restore_trailing_newline(orig: &str, modified: String) -> String {
    let had = orig.ends_with('\n');
    if had && !modified.ends_with('\n') {
        modified + "\n"
    } else if !had && modified.ends_with('\n') {
        modified[..modified.len() - 1].to_string()
    } else {
        modified
    }
}

/// `str.match(/.*(?:\n|$)/g).slice(0, -1)`: lines with their `\n`.
fn lines_keep(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s.split_inclusive('\n').map(String::from).collect();
    if s.is_empty() || s.ends_with('\n') {
        // the regex also yields an empty final match, which slice(0,-1) removes; for a text not
        // ending in '\n' the last real line is the one removed... except that the empty match at
        // the very end always exists, so the real last line stays.
    }
    if s.is_empty() {
        v.clear();
    }
    v
}

fn indent_of(line: &str) -> &str {
    let n = line.len() - line.trim_start_matches([' ', '\t']).len();
    &line[..n]
}

fn apply_indentation(lines: &[&str], target: &str) -> Vec<String> {
    if lines.is_empty() {
        return vec![];
    }
    let refi = indent_of(lines[0]);
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else if let Some(r) = l.strip_prefix(refi) {
                format!("{}{}", target, r)
            } else {
                format!("{}{}", target, l.trim_start())
            }
        })
        .collect()
}

pub struct Calc {
    pub content: String,
    pub occurrences: usize,
    pub fuzzy: Vec<(usize, usize)>,
}

fn exact(cur: &str, old: &str, new: &str, multi: bool) -> Option<Calc> {
    let n = cur.matches(old).count();
    if n == 0 {
        return None;
    }
    if !multi && n > 1 {
        return Some(Calc { content: cur.into(), occurrences: n, fuzzy: vec![] });
    }
    Some(Calc { content: restore_trailing_newline(cur, cur.replace(old, new)), occurrences: n, fuzzy: vec![] })
}

fn flexible(cur: &str, old: &str, new: &str, raw_new: &str) -> Option<Calc> {
    let mut src = lines_keep(cur);
    let search: Vec<&str> = old.split('\n').map(|l| l.trim()).collect();
    let repl: Vec<&str> = new.split('\n').collect();
    let mut count = 0;
    let mut i = 0usize;
    while src.len() >= search.len() && i <= src.len() - search.len() {
        let win = &src[i..i + search.len()];
        if win.iter().zip(&search).all(|(l, s)| l.trim() == *s) {
            count += 1;
            let ind = indent_of(&win[0]).to_string();
            let mut text = apply_indentation(&repl, &ind).join("\n");
            if !raw_new.is_empty() && win[win.len() - 1].ends_with('\n') && !text.ends_with('\n') {
                text.push('\n');
            }
            src.splice(i..i + search.len(), [text]);
        }
        i += 1;
    }
    if count == 0 {
        return None;
    }
    Some(Calc { content: restore_trailing_newline(cur, src.concat()), occurrences: count, fuzzy: vec![] })
}

/// `^([ \t]*)tok\s*tok\s*...` (multiline) without a regex engine: the tokens are whitespace-free
/// literals, so greedy whitespace skipping decides every match.
fn regex_tokens(old: &str) -> Vec<String> {
    let mut p = old.to_string();
    for d in ["(", ")", ":", "[", "]", "{", "}", ">", "<", "="] {
        p = p.split(d).collect::<Vec<_>>().join(&format!(" {} ", d));
    }
    p.split_whitespace().map(String::from).collect()
}

fn match_tokens_at(s: &str, mut pos: usize, toks: &[String]) -> Option<usize> {
    for (k, t) in toks.iter().enumerate() {
        if k > 0 {
            while let Some(c) = s[pos..].chars().next() {
                if c.is_whitespace() {
                    pos += c.len_utf8();
                } else {
                    break;
                }
            }
        }
        if s[pos..].starts_with(t.as_str()) {
            pos += t.len();
        } else {
            return None;
        }
    }
    Some(pos)
}

fn regex(cur: &str, old: &str, new: &str, multi: bool) -> Option<Calc> {
    let toks = regex_tokens(old);
    if toks.is_empty() {
        return None;
    }
    // every line start; a global match continues after the previous match's end
    let mut matches = Vec::new();
    let mut pos = 0;
    let starts: Vec<usize> = std::iter::once(0).chain(cur.match_indices('\n').map(|(i, _)| i + 1)).collect();
    for &ls in &starts {
        if ls < pos || ls > cur.len() {
            continue;
        }
        let ind_end = ls + indent_of(&cur[ls..]).len();
        if let Some(end) = match_tokens_at(cur, ind_end, &toks) {
            matches.push((ls, ind_end, end));
            pos = end.max(ls + 1);
        }
    }
    if matches.is_empty() {
        return None;
    }
    let n = matches.len();
    let repl: Vec<&str> = new.split('\n').collect();
    let mut out = String::new();
    let mut last = 0;
    for &(ls, ie, end) in matches.iter().take(if multi { n } else { 1 }) {
        out.push_str(&cur[last..ls]);
        out.push_str(&apply_indentation(&repl, &cur[ls..ie]).join("\n"));
        last = end;
    }
    out.push_str(&cur[last..]);
    Some(Calc { content: restore_trailing_newline(cur, out), occurrences: n, fuzzy: vec![] })
}

fn fuzzy(cur: &str, old_raw: &str, old: &str, new: &str) -> Option<Calc> {
    const THRESHOLD: f64 = 0.1;
    const WS: f64 = 0.1;
    if old_raw.chars().count() < 10 {
        return None;
    }
    let mut src = lines_keep(cur);
    let search: Vec<String> = lines_keep(old).iter().map(|l| l.trim_end().to_string()).collect();
    if (src.len() as f64) * (old_raw.chars().count() as f64).powi(2) > 4e8 || search.is_empty() {
        return None;
    }
    let n = search.len();
    let block = search.join("\n");
    let blen = block.chars().count() as f64;
    let strip = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let mut cands: Vec<(f64, usize)> = Vec::new();
    for i in 0..=src.len().saturating_sub(n) {
        if src.len() < n {
            break;
        }
        let win = src[i..i + n].iter().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n");
        let wl = win.chars().count() as f64;
        if (wl - blen).abs() / blen > THRESHOLD / WS {
            continue;
        }
        let raw = tools::levenshtein(&win, &block) as f64;
        let norm = tools::levenshtein(&strip(&win), &strip(&block)) as f64;
        let score = (norm + (raw - norm) * WS) / blen;
        if score <= THRESHOLD {
            cands.push((score, i));
        }
    }
    if cands.is_empty() {
        return None;
    }
    cands.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then(a.1.cmp(&b.1)));
    let mut sel: Vec<usize> = Vec::new();
    for (_, i) in cands {
        if !sel.iter().any(|&m| (m as i64 - i as i64).unsigned_abs() < n as u64) {
            sel.push(i);
        }
    }
    let mut ranges: Vec<(usize, usize)> = sel.iter().map(|&i| (i + 1, i + n)).collect();
    ranges.sort();
    sel.sort_by(|a, b| b.cmp(a));
    let repl: Vec<&str> = new.split('\n').collect();
    for &i in &sel {
        let ind = indent_of(&src[i]).to_string();
        let mut text = apply_indentation(&repl, &ind).join("\n");
        if src[i + n - 1].ends_with('\n') {
            text.push('\n');
        }
        src.splice(i..i + n, [text]);
    }
    Some(Calc { content: restore_trailing_newline(cur, src.concat()), occurrences: sel.len(), fuzzy: ranges })
}

/// `calculateReplacement`
pub fn calculate(cur: &str, old_raw: &str, new_raw: &str, multi: bool) -> Calc {
    let old = old_raw.replace("\r\n", "\n");
    let new = new_raw.replace("\r\n", "\n");
    let none = Calc { content: cur.into(), occurrences: 0, fuzzy: vec![] };
    if old.is_empty() {
        return none;
    }
    exact(cur, &old, &new, multi)
        .or_else(|| flexible(cur, &old, &new, new_raw))
        .or_else(|| regex(cur, &old, &new, multi))
        .or_else(|| fuzzy(cur, old_raw, &old, &new))
        .unwrap_or(none)
}

// ---------------------------------------------------------------------------------------------
// Diff snippet (diff-utils.ts getDiffContextSnippet, contextLines = 5)

/// Line tokens as jsdiff's `diffLines` sees them (each line with its '\n').
fn tokens(s: &str) -> Vec<&str> {
    s.split_inclusive('\n').collect()
}

pub fn diff_snippet(original: &str, new_content: &str) -> String {
    if original.is_empty() {
        return new_content.into();
    }
    let a_s = original.replace("\r\n", "\n");
    let b_s = new_content.replace("\r\n", "\n");
    let a = tokens(&a_s);
    let b = tokens(&b_s);
    // ranges of changes in new-line coordinates
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    if !am.is_empty() || !bm.is_empty() {
        if am.len().saturating_mul(bm.len()) <= 4_000_000 {
            // LCS over the middle, then walk the edit script
            let (n, m) = (am.len(), bm.len());
            let mut dp = vec![0u32; (n + 1) * (m + 1)];
            for i in (0..n).rev() {
                for j in (0..m).rev() {
                    dp[i * (m + 1) + j] = if am[i] == bm[j] { dp[(i + 1) * (m + 1) + j + 1] + 1 } else { dp[(i + 1) * (m + 1) + j].max(dp[i * (m + 1) + j + 1]) };
                }
            }
            let (mut i, mut j) = (0, 0);
            while i < n || j < m {
                if i < n && j < m && am[i] == bm[j] {
                    i += 1;
                    j += 1;
                } else if j < m && (i == n || dp[i * (m + 1) + j + 1] >= dp[(i + 1) * (m + 1) + j]) {
                    let st = j;
                    while j < m && !(i < n && am[i] == bm[j]) && (i == n || dp[i * (m + 1) + j + 1] >= dp[(i + 1) * (m + 1) + j]) {
                        j += 1;
                    }
                    ranges.push((pre + st, pre + j));
                } else {
                    i += 1;
                    ranges.push((pre + j, pre + j));
                }
            }
        } else {
            ranges.push((pre, pre));
            ranges.push((pre, pre + bm.len()));
        }
    }
    if ranges.is_empty() {
        return new_content.into();
    }
    let new_lines: Vec<&str> = tools::split_lines(new_content);
    let total = new_lines.len();
    let mut exp: Vec<(usize, usize)> = ranges.iter().map(|&(s, e)| (s.saturating_sub(5), (e + 5).min(total))).collect();
    exp.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for r in exp {
        match merged.last_mut() {
            Some(c) if r.0 <= c.1 => c.1 = c.1.max(r.1),
            _ => merged.push(r),
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let mut last = 0;
    for (s0, e0) in merged {
        if s0 > last {
            parts.push("...".into());
        }
        parts.push(new_lines[s0..e0].join("\n"));
        last = e0;
    }
    if last < total {
        parts.push("...".into());
    }
    parts.join("\n")
}

// ---------------------------------------------------------------------------------------------
// Path correction (utils/pathCorrector.ts correctPath)

fn correct_path(ctx: &Ctx, p: &str) -> PathBuf {
    let direct = tools::resolve(&ctx.workdir, p);
    if direct.exists() {
        return direct;
    }
    let want = p.trim_start_matches("./").replace('\\', "/");
    let base = match Path::new(&want).file_name() {
        Some(b) => b.to_string_lossy().to_string(),
        None => return direct,
    };
    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([ctx.workdir.clone()]);
    let mut dirs = 0;
    while let Some(d) = queue.pop_front() {
        dirs += 1;
        if dirs > 50 {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for e in ents {
            let name = e.file_name().to_string_lossy().to_string();
            let path = e.path();
            if path.is_dir() {
                if !["node_modules", ".git"].contains(&name.as_str()) && !ctx.ig.ignored(&path, true, true, true) {
                    queue.push_back(path);
                }
            } else if name == base && tools::rel_slash(&ctx.workdir, &path).ends_with(&want) {
                found.push(path);
            }
        }
    }
    if found.len() == 1 {
        found.pop().unwrap()
    } else {
        direct
    }
}

// ---------------------------------------------------------------------------------------------
// The tool

pub fn replace(ctx: &Ctx, a: &Json) -> Out {
    let fp = s(a, "file_path").unwrap_or("");
    let old = s(a, "old_string").unwrap_or("");
    let new = s(a, "new_string").unwrap_or("");
    let multi = tools::b(a, "allow_multiple").unwrap_or(false);
    if fp.is_empty() {
        return Out::err("The 'file_path' parameter must be non-empty.");
    }
    let old_ph = placeholders(old);
    if placeholders(new).iter().any(|p| !old_ph.contains(p)) {
        return Out::err("`new_string` contains an omission placeholder (for example 'rest of methods ...'). Provide exact literal replacement text.");
    }
    let abs = if Path::new(fp).is_absolute() {
        tools::realpath(Path::new(&fp.replace('\0', "")))
    } else if !old.is_empty() {
        let c = correct_path(ctx, fp);
        if c.exists() { tools::realpath(&c) } else { tools::tool_path(ctx, fp) }
    } else {
        tools::tool_path(ctx, fp)
    };
    if let Err(e) = check_access(ctx, &abs) {
        return Out::err(e);
    }
    let raw = match std::fs::read(&abs) {
        Ok(b) => Some(tools::decode(&b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Out::err(format!("Error preparing edit: {}", e)),
    };
    let Some(raw) = raw else {
        if old.is_empty() {
            if let Some(p) = abs.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            if let Err(e) = std::fs::write(&abs, new) {
                return Out::err(tools::write_error(&abs, &e));
            }
            let mut out = format!("Created new file: {} with provided content. Here is the updated code:\n{}", abs.display(), new);
            out.push_str(&jit_context(ctx, &abs));
            return Out::ok(out);
        }
        return Out::err(format!("File not found: {}", abs.display()));
    };
    if old.is_empty() {
        return Out::err(format!("File already exists, cannot create: {}", abs.display()));
    }
    let crlf = raw.contains("\r\n");
    let cur = raw.replace("\r\n", "\n");
    let c = calculate(&cur, old, new, multi);
    if c.occurrences == 0 {
        return Out::err(format!("Could not find an exact match for 'old_string' in '{}'. If previous edits modified the file or you are modifying lines outside your recent read window, please use ReadFile to inspect the target lines before retrying with an exact 'old_string'.", fp));
    }
    if !multi && c.occurrences != 1 {
        return Out::err(format!("Failed to edit, Expected 1 occurrence but found {} for old_string in file: {}. If you intended to replace multiple occurrences, set 'allow_multiple' to true.", c.occurrences, fp));
    }
    if old.replace("\r\n", "\n") == new.replace("\r\n", "\n") {
        return Out::err(format!("No changes to apply. The old_string and new_string are identical in file: {}", fp));
    }
    let disk = if crlf { c.content.replace('\n', "\r\n") } else { c.content.clone() };
    if let Err(e) = std::fs::write(&abs, disk) {
        return Out::err(tools::write_error(&abs, &e));
    }
    let mut out = format!("Successfully modified file: {} ({} replacements). Here is the updated code:\n{}", abs.display(), c.occurrences, diff_snippet(&cur, &c.content));
    if !c.fuzzy.is_empty() {
        let r: Vec<String> = c.fuzzy.iter().map(|&(s0, e0)| if s0 == e0 { s0.to_string() } else { format!("{}-{}", s0, e0) }).collect();
        out.push_str(&format!(" Applied fuzzy match at line{} {}.", if r.len() > 1 { "s" } else { "" }, r.join(", ")));
    }
    out.push_str(&jit_context(ctx, &abs));
    Out::ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_like_gemini_cli() {
        assert!(has_omission("// rest of code ..."));
        assert!(has_omission("(unchanged code ...)"));
        assert!(!has_omission("# rest of code ..."));
        assert!(!has_omission("rest of the story ... continues"));
    }

    #[test]
    fn strategies() {
        let c = calculate("hello world\n", "hello world", "hello gemini", false);
        assert_eq!((c.content.as_str(), c.occurrences), ("hello gemini\n", 1));
        // flexible: indentation differs
        let c = calculate("fn a() {\n    let x = 1;\n    let y = 2;\n}\n", "let x = 1;\nlet y = 2;", "let x = 3;\nlet y = 4;", false);
        assert_eq!(c.content, "fn a() {\n    let x = 3;\n    let y = 4;\n}\n");
        // regex: whitespace inside tokens differs
        let c = calculate("  if (a==b) {\n  }\n", "if ( a == b ) {", "if (a != b) {", false);
        assert_eq!(c.content, "  if (a != b) {\n  }\n");
        // trailing newline kept as in the original
        let c = calculate("a\nb", "b", "END\n", false);
        assert_eq!(c.content, "a\nEND");
        // `$` literal
        let c = calculate("x\n", "x", "$& $1 $$", false);
        assert_eq!(c.content, "$& $1 $$\n");
    }

    #[test]
    fn fuzzy_reports_lines() {
        let src = "line one\nfunction computeTotal(items) {\n  return items.length;\n}\nend\n";
        let c = calculate(src, "function computeTotl(items) {\n  return items.length;", "function computeTotal(xs) {\n  return xs.length;", false);
        assert_eq!(c.fuzzy, vec![(2, 3)]);
        assert_eq!(c.content, "line one\nfunction computeTotal(xs) {\n  return xs.length;\n}\nend\n");
    }

    #[test]
    fn snippets() {
        assert_eq!(diff_snippet("hello world\n", "hello gemini\n"), "hello gemini\n");
        let orig: String = (1..=30).map(|i| format!("L{}\n", i)).collect();
        let new = orig.replace("L18\n", "CHANGED\n");
        let want = format!("...\n{}\n...", (13..=23).map(|i| if i == 18 { "CHANGED".to_string() } else { format!("L{}", i) }).collect::<Vec<_>>().join("\n"));
        assert_eq!(diff_snippet(&orig, &new), want);
        assert_eq!(diff_snippet("same\n", "same\n"), "same\n");
    }
}
