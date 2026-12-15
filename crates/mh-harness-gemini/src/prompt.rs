//! The system prompt: gemini-cli's `getCoreSystemPrompt` output for the modern (Gemini 3+) snippet
//! set, non-interactive, YOLO approval, this harness's tool set, no skills / sub-agents / topic
//! narration. The text in `upstream/` is gemini-cli's own rendering, captured verbatim; only the
//! parts gemini-cli itself varies per environment are filled in here:
//!
//! - the private project memory and global memory paths (Operational Guidelines);
//! - `# Git Repository` when the working directory is inside a git repository;
//! - `# Contextual Instructions (GEMINI.md)` + `<loaded_context>` when `~/.gemini/GEMINI.md` exists
//!   (`renderFinalShell`; project-level GEMINI.md files go to the session context instead).
//!
//! Finally, like `PromptProvider`, runs of 3+ newlines collapse to 2.

use crate::context;
use std::path::{Path, PathBuf};

const BASE: &str = include_str!("upstream/system_base.md");
const GIT: &str = include_str!("upstream/system_git.md");
const MEMORY_HEAD: &str = include_str!("upstream/system_memory_head.md");

pub struct Env {
    pub private_memory_md: PathBuf,
    pub global_gemini_md: PathBuf,
    pub git: bool,
    /// Global memory files (path, content) for `<loaded_context>`.
    pub global_memory: Vec<(PathBuf, String)>,
}

impl Env {
    pub fn detect(workdir: &Path, gemini_home: &Path) -> Env {
        let global = gemini_home.join("GEMINI.md");
        let global_memory = context::read_memory_file(&global).map(|c| vec![(global.clone(), c)]).unwrap_or_default();
        Env { private_memory_md: context::project_temp_dir(workdir, gemini_home).join("memory").join("MEMORY.md"), global_gemini_md: global, git: context::is_git_repository(workdir), global_memory }
    }
}

fn norm(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// `<loaded_context>` with one `--- Context from: ... ---` section per file.
pub fn loaded_context(files: &[(PathBuf, String)]) -> String {
    let mut s = String::from("<loaded_context>\n");
    for (p, c) in files {
        let p = p.to_string_lossy();
        s.push_str(&format!("--- Context from: {} ---\n{}\n--- End of Context from: {} ---\n", p, c.trim(), p));
    }
    s.push_str("</loaded_context>");
    s
}

pub fn system_prompt(env: &Env) -> String {
    let mut s = BASE.replace("{PRIVATE_MEMORY_MD}", &norm(&env.private_memory_md)).replace("{GLOBAL_GEMINI_MD}", &norm(&env.global_gemini_md));
    if env.git {
        s.push_str(GIT);
    }
    if !env.global_memory.is_empty() {
        s.push_str(MEMORY_HEAD);
        s.push_str(&loaded_context(&env.global_memory));
    }
    collapse_newlines(&s)
}

/// `.replace(/\n{3,}/g, '\n\n')`
pub fn collapse_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut run = 0;
    for c in s.chars() {
        if c == '\n' {
            run += 1;
            if run <= 2 {
                out.push(c);
            }
        } else {
            run = 0;
            out.push(c);
        }
    }
    out
}
