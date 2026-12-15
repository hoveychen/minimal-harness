//! File-tree walking and glob matching (self-contained replacement for ripgrep's file listing).

use regex_lite::Regex;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Translate a glob into an anchored regex. `**/` spans directories, `*`/`?` stay within one
/// segment, `{a,b}` alternates, `[...]` passes through.
pub fn glob_regex(glob: &str) -> Result<Regex, String> {
    let mut re = String::from("^");
    let c: Vec<char> = glob.chars().collect();
    let mut i = 0;
    let mut brace = 0;
    while i < c.len() {
        let ch = c[i];
        match ch {
            '*' => {
                if i + 1 < c.len() && c[i + 1] == '*' {
                    if i + 2 < c.len() && c[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                        continue;
                    }
                    re.push_str(".*");
                    i += 2;
                    continue;
                }
                re.push_str("[^/]*");
            }
            '?' => re.push_str("[^/]"),
            '{' => {
                brace += 1;
                re.push_str("(?:");
            }
            '}' if brace > 0 => {
                brace -= 1;
                re.push(')');
            }
            ',' if brace > 0 => re.push('|'),
            '[' => {
                if let Some(end) = c[i + 1..].iter().position(|&x| x == ']') {
                    let inner: String = c[i + 1..i + 1 + end].iter().collect();
                    let inner = inner.strip_prefix('!').map(|s| format!("^{}", s)).unwrap_or(inner);
                    re.push('[');
                    re.push_str(&inner.replace('\\', "\\\\"));
                    re.push(']');
                    i += end + 2;
                    continue;
                }
                re.push_str("\\[");
            }
            c if "\\.+()|^$".contains(c) || c == ']' || c == '}' || c == ',' => {
                if c == ',' {
                    re.push(',');
                } else {
                    re.push('\\');
                    re.push(c);
                }
            }
            c => re.push(c),
        }
        i += 1;
    }
    re.push('$');
    Regex::new(&re).map_err(|e| format!("invalid glob {:?}: {}", glob, e))
}

pub struct Matcher {
    re: Regex,
    basename: bool,
}

impl Matcher {
    pub fn new(glob: &str) -> Result<Matcher, String> {
        let g = glob.strip_prefix("./").unwrap_or(glob);
        Ok(Matcher { re: glob_regex(g)?, basename: !g.contains('/') })
    }
    /// `rel` uses '/' separators, relative to the search root.
    pub fn is_match(&self, rel: &str) -> bool {
        if self.basename {
            self.re.is_match(rel.rsplit('/').next().unwrap_or(rel))
        } else {
            self.re.is_match(rel)
        }
    }
}

pub struct Entry {
    pub path: PathBuf,
    pub rel: String,
    pub mtime: SystemTime,
}

/// Walk regular files under `root` (hidden included, symlinked dirs not followed).
/// `skip_vcs` skips `.git` directories. Stops after `cap` files.
pub fn walk(root: &Path, skip_vcs: bool, cap: usize, f: &mut dyn FnMut(Entry) -> bool) {
    let mut stack = vec![root.to_path_buf()];
    let mut n = 0;
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_unstable_by_key(|e| e.file_name());
        for e in ents.into_iter().rev() {
            let ft = match e.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let p = e.path();
            if ft.is_dir() {
                if skip_vcs && e.file_name() == ".git" {
                    continue;
                }
                stack.push(p);
            } else if ft.is_file() || (ft.is_symlink() && p.is_file()) {
                n += 1;
                if n > cap {
                    return;
                }
                let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                let mtime = e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                if !f(Entry { path: p, rel, mtime }) {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn globs() {
        let m = Matcher::new("**/*.rs").unwrap();
        assert!(m.is_match("src/a.rs") && m.is_match("a.rs") && !m.is_match("a.rsx"));
        let m = Matcher::new("*.{js,ts}").unwrap();
        assert!(m.is_match("x/y/z.ts") && !m.is_match("z.py"));
        let m = Matcher::new("src/*.rs").unwrap();
        assert!(m.is_match("src/a.rs") && !m.is_match("src/b/a.rs"));
    }
}
