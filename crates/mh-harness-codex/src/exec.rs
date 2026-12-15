//! Port of openai/codex's default unified exec tools, `exec_command` and `write_stdin`.
//! It has no third-party dependencies apart from `mh_core::json::Json` and `mh_core::util`.
//!
//! Upstream: <https://github.com/openai/codex>, tag `rust-v0.177.4`, commit `50c90d2e`,
//! licensed Apache-2.0. This file is a derivative work. Portions are Copyright OpenAI,
//! licensed under the Apache License, Version 2.0. Ported from:
//! - `codex-rs/core/src/unified_exec/{mod.rs,process_manager.rs,process.rs,output.rs,errors.rs}`
//!   (`oneshot.rs`, `command_sessions.rs`, `shell_snapshot.rs` were read and deliberately left out)
//! - `codex-rs/core/src/tools/handlers/unified_exec.rs` and `unified_exec/{exec_command.rs,
//!   write_stdin.rs,preparation.rs}`, `core/src/tools/handlers/mod.rs` (`parse_arguments`,
//!   `resolve_sandbox_permissions`), `core/src/exec_policy.rs` (`prompt_is_rejected_by_policy`)
//! - `codex-rs/core/src/tools/context.rs` (`ExecCommandToolOutput::response_header/response_text`,
//!   `AbortedToolOutput`)
//! - `codex-rs/utils/output-truncation/src/lib.rs`, `utils/string/src/truncate.rs`,
//!   `utils/head-tail-buffer/src/lib.rs`, `protocol/src/protocol.rs` (`TruncationPolicy`)
//! - `codex-rs/shell-command/src/shell_detect.rs`, `core/src/shell.rs` (shell choice, argv)
//! - `codex-rs/utils/pty/src/{pipe.rs,pty.rs,process.rs,process_group.rs}` (spawn and kill)
//! - `codex-rs/protocol/src/shell_environment.rs` (non-inheritable env vars)
//!
//! The fixed setting is the one codex uses for `sandbox_mode = danger-full-access` with
//! `approval_policy = never`. There is no sandbox and no approval. The model truncation policy is
//! `Tokens(10000)`, which every model in `models-manager/models.json` uses. Login shells are
//! allowed (`allow_login_shell` defaults to true). `unified_exec_tty` is on (it is Stable and on
//! by default).
//!
//! # Differences from upstream
//! 1. Concurrency uses blocking std threads (reader threads, a waiter thread, a Condvar) instead of
//!    tokio. Collection still follows `collect_output_until_deadline`: it drains, exits once the
//!    process has exited *and* the output has closed, and caps the wait for closure after exit at
//!    50 ms. Abort is checked every 20 ms.
//! 2. **Abort** (requirement 4): while `exec_command` or `write_stdin` is waiting, an abort kills
//!    the process group (SIGKILL) and removes the session. Upstream leaves a yielded process
//!    registered after cancellation, and `write_stdin` polls are not cancellable. The aborted
//!    texts are copied from upstream: `Wall time: {secs:.1} seconds\naborted by user` for
//!    exec_command and `aborted by user after {secs:.1}s` for write_stdin.
//! 3. Not ported: shell snapshots (v1/v2), the exec-server and remote environments, the
//!    sandbox and sandbox-denial heuristics, the network proxy and network approvals, stdin
//!    approval and Guardian review, `apply_patch` interception, the hooks
//!    (PreToolUse/PostToolUse), skill events and telemetry, plugin metrics, one-shot mode
//!    (`timeout_ms` is parsed and ignored), and `additional_permissions` checks. Also not ported:
//!    begin/end/interaction event emission, and the retained transcript buffer (only the pending
//!    buffer that feeds the model is kept).
//! 4. Codex-identity env vars are not injected: `CODEX_THREAD_ID`, `CODEX_SESSION_ID`,
//!    `CODEX_TOOL_CALL_ID`, `CODEX_VERSION`, `CODEX_PERMISSION_PROFILE` and
//!    `CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS`. The `UNIFIED_EXEC_ENV` set *is* applied verbatim,
//!    including `CODEX_CI=1`. Non-inheritable vars and `CODEX_PLUGIN_METRICS_OUTPUT` are removed.
//!    The environment is inherited in full, as with the default `shell_environment_policy`
//!    (`inherit=all`, `ignore_default_excludes=true`).
//! 5. Argument errors: `serde_json` appends ` at line L column C`. Arguments arrive here already
//!    parsed (`&Json`), so that suffix is missing. The rest of each message (`missing field
//!    \`cmd\``, `invalid type: string "x", expected u64`, and so on) is reproduced. A JSON float
//!    with an integral value, such as `5.0`, is accepted where serde would reject it.
//! 6. PTY: a minimal pseudo-terminal built on `posix_openpt` via libc FFI, sized 24x80, using
//!    setsid and TIOCSCTTY. Upstream's terminal-query responder, which answers DSR/DA queries
//!    such as cursor position, is not ported. The `SHELL` env default that portable-pty adds is
//!    also skipped. Upstream decodes a PTY exit status through portable-pty; this port uses
//!    the same `code` or `128+signal` rule as pipes.
//! 7. The user's login shell comes from `getpwuid` (not `getpwuid_r`) under a process-local
//!    mutex. The struct layout is declared for Linux and macOS only; other unixes fall back to
//!    `$SHELL`. `which` is a plain PATH search.
//! 8. Not supported off unix: `exec_command` returns a CreateProcess-style error.
//! 9. `is_error` is true for every `FunctionCallError::RespondToModel` text and every aborted
//!    output. A normal result is false, matching upstream's `success: Some(true)`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use mh_core::json::Json;

// ---------------------------------------------------------------------------------------------
// Constants (unified_exec/mod.rs, process.rs, process_manager.rs, handlers)
// ---------------------------------------------------------------------------------------------

pub const MIN_YIELD_TIME_MS: u64 = 250;
/// Minimum yield time for an empty `write_stdin`.
pub const MIN_EMPTY_YIELD_TIME_MS: u64 = 5_000;
pub const MAX_YIELD_TIME_MS: u64 = 30_000;
pub const DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
pub const UNIFIED_EXEC_OUTPUT_MAX_BYTES: usize = 1024 * 1024; // 1 MiB
pub const UNIFIED_EXEC_OUTPUT_MAX_TOKENS: usize = UNIFIED_EXEC_OUTPUT_MAX_BYTES / 4;
pub const MAX_UNIFIED_EXEC_PROCESSES: usize = 64;
const DEFAULT_EXEC_YIELD_TIME_MS: u64 = 10_000;
const DEFAULT_WRITE_STDIN_YIELD_TIME_MS: u64 = 250;
const EARLY_EXIT_GRACE_PERIOD: Duration = Duration::from_millis(150);
const POST_EXIT_CLOSE_WAIT_CAP: Duration = Duration::from_millis(50);
const EXEC_COMMAND_REJECTION_MAX_BYTES: usize = 900;
const INTERRUPT: &str = "\u{3}";
const ABORT_POLL: Duration = Duration::from_millis(20);
/// `allow_login_shell` config default (core/src/config/mod.rs: `unwrap_or(true)`).
const ALLOW_LOGIN_SHELL: bool = true;
/// Model truncation policy (models.json: `{"mode":"tokens","limit":10000}`).
const MODEL_TRUNCATION_POLICY: TruncationPolicy = TruncationPolicy::Tokens(10_000);
/// `UnifiedExecProcessManager::default()` → `new(DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)`.
const MAX_WRITE_STDIN_YIELD_TIME_MS: u64 = if DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS > MIN_EMPTY_YIELD_TIME_MS {
    DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS
} else {
    MIN_EMPTY_YIELD_TIME_MS
};

const UNIFIED_EXEC_ENV: [(&str, &str); 10] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("CODEX_CI", "1"),
];

/// protocol/src/shell_environment.rs `NON_INHERITABLE_ENV_VARS`, plus the plugin metrics var
/// removed by `strip_output_env`.
const REMOVED_ENV_VARS: &[&str] = &[
    "CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN",
    "NODE_REPL_AUTH_TOKEN",
    "CODEX_GUARDIAN_DECISIONS_API_KEY",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_IDENTITY_TOKEN_SOURCE",
    "OPENAI_SPIFFE_AUDIENCE",
    "OPENAI_SPIFFE_ID",
    "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    "CODEX_PLUGIN_METRICS_OUTPUT",
];

// ---------------------------------------------------------------------------------------------
// Token/byte truncation (utils/string/src/truncate.rs, utils/output-truncation, protocol)
// ---------------------------------------------------------------------------------------------

const APPROX_BYTES_PER_TOKEN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncationPolicy {
    Bytes(usize),
    Tokens(usize),
}

impl TruncationPolicy {
    pub fn token_budget(&self) -> usize {
        match *self {
            TruncationPolicy::Bytes(b) => usize::try_from(approx_tokens_from_byte_count(b)).unwrap_or(usize::MAX),
            TruncationPolicy::Tokens(t) => t,
        }
    }
    pub fn byte_budget(&self) -> usize {
        match *self {
            TruncationPolicy::Bytes(b) => b,
            TruncationPolicy::Tokens(t) => approx_bytes_for_tokens(t),
        }
    }
    fn mul(self, m: f64) -> Self {
        match self {
            TruncationPolicy::Bytes(b) => TruncationPolicy::Bytes((b as f64 * m).ceil() as usize),
            TruncationPolicy::Tokens(t) => TruncationPolicy::Tokens((t as f64 * m).ceil() as usize),
        }
    }
}

/// Adds the existing 20% allowance for serialization and headers.
fn with_serialization_allowance(policy: TruncationPolicy) -> TruncationPolicy {
    policy.mul(1.2)
}

pub fn approx_token_count(text: &str) -> usize {
    text.len().saturating_add(APPROX_BYTES_PER_TOKEN.saturating_sub(1)) / APPROX_BYTES_PER_TOKEN
}

pub const fn approx_bytes_for_tokens(tokens: usize) -> usize {
    tokens.saturating_mul(APPROX_BYTES_PER_TOKEN)
}

pub fn approx_tokens_from_byte_count(bytes: usize) -> u64 {
    (bytes as u64).saturating_add((APPROX_BYTES_PER_TOKEN as u64).saturating_sub(1)) / (APPROX_BYTES_PER_TOKEN as u64)
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    if i > s.len() {
        return s.len();
    }
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn split_budget(budget: usize) -> (usize, usize) {
    let left = budget / 2;
    (left, budget - left)
}

fn assemble_truncated_output(prefix: &str, suffix: &str, marker: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + marker.len() + suffix.len() + 1);
    out.push_str(prefix);
    out.push_str(marker);
    out.push_str(suffix);
    out
}

/// `plan_token_truncation` + `TextTruncation::apply`.
fn truncate_tokens(s: &str, max_tokens: usize) -> Option<String> {
    let max_bytes = approx_bytes_for_tokens(max_tokens);
    if s.len() <= max_bytes {
        return None;
    }
    let (left_budget, right_budget) = split_budget(max_bytes);
    let start = floor_char_boundary(s, left_budget);
    let end = ceil_char_boundary(s, s.len() - right_budget);
    let removed_tokens = approx_tokens_from_byte_count(s.len() - max_bytes);
    let marker = format!("…{removed_tokens} tokens truncated…");
    Some(assemble_truncated_output(&s[..start], &s[end..], &marker))
}

fn split_string(s: &str, beginning_bytes: usize, end_bytes: usize) -> (usize, &str, &str) {
    if s.is_empty() {
        return (0, "", "");
    }
    let len = s.len();
    let tail_start_target = len.saturating_sub(end_bytes);
    let mut prefix_end = 0usize;
    let mut suffix_start = len;
    let mut removed_chars = 0usize;
    let mut suffix_started = false;
    for (idx, ch) in s.char_indices() {
        let char_end = idx + ch.len_utf8();
        if char_end <= beginning_bytes {
            prefix_end = char_end;
            continue;
        }
        if idx >= tail_start_target {
            if !suffix_started {
                suffix_start = idx;
                suffix_started = true;
            }
            continue;
        }
        removed_chars = removed_chars.saturating_add(1);
    }
    if suffix_start < prefix_end {
        suffix_start = prefix_end;
    }
    (removed_chars, &s[..prefix_end], &s[suffix_start..])
}

/// Retain at most `max_bytes` from a string's ends and add a character-count marker.
pub fn truncate_middle_chars(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let (l, r) = split_budget(max_bytes);
    let (removed_chars, left, right) = split_string(s, l, r);
    assemble_truncated_output(left, right, &format!("…{removed_chars} chars truncated…"))
}

pub fn truncate_text(content: &str, policy: TruncationPolicy) -> String {
    match policy {
        TruncationPolicy::Bytes(b) => truncate_middle_chars(content, b),
        TruncationPolicy::Tokens(t) => truncate_tokens(content, t).unwrap_or_else(|| content.to_owned()),
    }
}

pub fn formatted_truncate_text(content: &str, policy: TruncationPolicy) -> String {
    if content.len() <= policy.byte_budget() {
        return content.to_string();
    }
    let original_token_count = approx_token_count(content);
    let total_lines = content.lines().count();
    let header = format!(
        "Warning: truncated output (original token count: {original_token_count})\nTotal output lines: {total_lines}\n\n"
    );
    header + &truncate_text(content, policy)
}

// ---------------------------------------------------------------------------------------------
// HeadTailBuffer (utils/head-tail-buffer/src/lib.rs)
// ---------------------------------------------------------------------------------------------

/// Capped buffer keeping a stable prefix (half) and the newest suffix (half).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HeadTailBuffer<const MAX_BYTES: usize> {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    omitted_bytes: usize,
}

impl<const MAX_BYTES: usize> HeadTailBuffer<MAX_BYTES> {
    const HEAD_BUDGET: usize = MAX_BYTES / 2;
    const TAIL_BUDGET: usize = MAX_BYTES - MAX_BYTES / 2;

    pub fn retained_bytes(&self) -> usize {
        self.head.len().saturating_add(self.tail.len())
    }
    pub fn omitted_bytes(&self) -> usize {
        self.omitted_bytes
    }
    pub fn total_bytes(&self) -> usize {
        self.retained_bytes().saturating_add(self.omitted_bytes)
    }
    pub fn push_chunk(&mut self, chunk: &[u8]) {
        let rest = self.fill_head(chunk);
        self.push_tail(rest);
    }
    fn fill_head<'a>(&mut self, chunk: &'a [u8]) -> &'a [u8] {
        let remaining_head = Self::HEAD_BUDGET.saturating_sub(self.head.len());
        let n = remaining_head.min(chunk.len());
        self.head.extend_from_slice(&chunk[..n]);
        &chunk[n..]
    }
    fn push_tail(&mut self, chunk: &[u8]) {
        let remaining_tail = Self::TAIL_BUDGET.saturating_sub(self.tail.len());
        let excess_tail = chunk.len().saturating_sub(remaining_tail);
        self.omitted_bytes = self.omitted_bytes.saturating_add(excess_tail);
        let chunk = match excess_tail.checked_sub(self.tail.len()) {
            None => {
                self.tail.drain(..excess_tail);
                chunk
            }
            Some(skip) => {
                self.tail.clear();
                &chunk[skip..]
            }
        };
        self.tail.extend(chunk.iter().copied());
    }
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.retained_bytes());
        out.extend_from_slice(&self.head);
        out.extend(self.tail.iter().copied());
        out
    }
    pub fn to_bytes_with_omission_marker(&self) -> Vec<u8> {
        if self.omitted_bytes == 0 {
            return self.to_bytes();
        }
        let marker = format_output_omission_marker(self.omitted_bytes);
        let mut out = Vec::with_capacity(self.retained_bytes() + marker.len() + 2);
        out.extend_from_slice(&self.head);
        out.push(b'\n');
        out.extend_from_slice(marker.as_bytes());
        out.push(b'\n');
        out.extend(self.tail.iter().copied());
        out
    }
    /// Append a later buffer with the same budget, preserving the concatenated summary.
    pub fn push_buffer(&mut self, buffer: Self) {
        let HeadTailBuffer { head, tail, omitted_bytes } = buffer;
        self.omitted_bytes = self.omitted_bytes.saturating_add(omitted_bytes);
        let overflow: Vec<u8> = if self.head.is_empty() {
            self.head = head;
            Vec::new()
        } else {
            self.fill_head(&head).to_vec()
        };
        if tail.len() == Self::TAIL_BUDGET {
            self.omitted_bytes = self.omitted_bytes.saturating_add(self.tail.len()).saturating_add(overflow.len());
            self.tail = tail;
        } else {
            self.push_tail(&overflow);
            if self.tail.is_empty() {
                self.tail = tail;
            } else {
                let (first, second) = tail.as_slices();
                self.push_tail(first);
                self.push_tail(second);
            }
        }
    }
}

pub fn format_output_omission_marker(omitted_bytes: usize) -> String {
    format!("... {omitted_bytes} bytes omitted ...")
}

type OutputBuffer = HeadTailBuffer<UNIFIED_EXEC_OUTPUT_MAX_BYTES>;

// ---------------------------------------------------------------------------------------------
// CapturedStream + ExecCommandToolOutput rendering (output.rs, tools/context.rs)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
struct CapturedStream {
    text: String,
    omitted_bytes: usize,
}

impl CapturedStream {
    fn from_buffer<const N: usize>(b: &HeadTailBuffer<N>) -> Self {
        CapturedStream {
            text: String::from_utf8_lossy(&b.to_bytes_with_omission_marker()).into_owned(),
            omitted_bytes: b.omitted_bytes(),
        }
    }

    fn render(&self, policy: TruncationPolicy, original_tokens: Option<usize>) -> String {
        if self.omitted_bytes == 0 {
            return formatted_truncate_text(&self.text, policy);
        }
        let truncated = truncate_text(&self.text, policy);
        let marker = format_output_omission_marker(self.omitted_bytes);
        let notice = if truncated.contains(&marker) { String::new() } else { format!("{marker}\n") };
        if self.text.len() <= policy.byte_budget() {
            if notice.is_empty() {
                return truncated;
            }
            return format!("{notice}{truncated}");
        }
        let tokens = original_tokens.unwrap_or_else(|| approx_token_count(&self.text));
        format!("Warning: truncated output (original token count: {tokens})\n{notice}\n{truncated}")
    }
}

struct ExecCommandToolOutput {
    chunk_id: String,
    wall_time: Duration,
    raw_output: CapturedStream,
    max_output_tokens: Option<usize>,
    process_id: Option<i32>,
    exit_code: Option<i32>,
    original_token_count: Option<usize>,
}

impl ExecCommandToolOutput {
    /// `code_mode_result`: what `tools.exec_command` / `tools.write_stdin` resolve to in code mode
    /// (serde_json with preserve_order: fields in struct order, `None`s skipped).
    fn code_mode_result(&self) -> Json {
        let mut o = Json::obj();
        if !self.chunk_id.is_empty() {
            o.set("chunk_id", self.chunk_id.as_str());
        }
        o.set("wall_time_seconds", Json::Num(self.wall_time.as_secs_f64()));
        if let Some(c) = self.exit_code {
            o.set("exit_code", c as f64);
        }
        if let Some(p) = self.process_id {
            o.set("session_id", p as f64);
        }
        if let Some(n) = self.original_token_count {
            o.set("original_token_count", n as f64);
        }
        let output = match self.max_output_tokens {
            Some(max) => self.raw_output.render(TruncationPolicy::Tokens(max), self.original_token_count),
            None => self.raw_output.text.clone(),
        };
        o.set("output", output);
        o
    }
}

fn generate_chunk_id() -> String {
    let r = mh_core::util::rand64();
    (0..6).map(|i| format!("{:x}", (r >> (i * 4)) & 0xf)).collect()
}

// ---------------------------------------------------------------------------------------------
// serde-like argument validation (messages mirror serde / serde_json, minus line/column)
// ---------------------------------------------------------------------------------------------

const PARSE_PREFIX: &str = "failed to parse function arguments: ";

/// serde_json's ` at line 1 column N` for an error on `key`'s value (after the value) or, without a
/// key, at the end of the object; code mode passes `JSON.stringify` output, compact like ours.
fn perr(e: String, args: &Json, key: Option<&str>) -> String {
    let raw = args.to_string();
    let col = key.and_then(|k| value_end(&raw, k)).unwrap_or(raw.len());
    format!("{PARSE_PREFIX}{e} at line 1 column {}", raw[..col.min(raw.len())].chars().count())
}

/// Byte offset just past the value of the top-level `key` in compact JSON.
fn value_end(raw: &str, key: &str) -> Option<usize> {
    let b = raw.as_bytes();
    let pat = format!("{}:", Json::Str(key.to_string()));
    let (mut i, mut depth, mut in_str) = (0usize, 0i32, false);
    let mut start = None;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 1;
            } else if c == b'"' {
                in_str = false;
            }
        } else if depth == 1 && c == b'"' && raw[i..].starts_with(&pat) {
            start = Some(i + pat.len());
            break;
        } else if c == b'"' {
            in_str = true;
        } else if c == b'{' || c == b'[' {
            depth += 1;
        } else if c == b'}' || c == b']' {
            depth -= 1;
        }
        i += 1;
    }
    let mut i = start?;
    let (mut depth, mut in_str) = (0i32, false);
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 1;
            } else if c == b'"' {
                in_str = false;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                b',' | b'}' if depth == 0 => return Some(i),
                _ => {}
            }
        }
        i += 1;
    }
    Some(b.len())
}

fn unexpected(v: &Json) -> String {
    match v {
        Json::Null => "null".to_string(),
        Json::Bool(b) => format!("boolean `{b}`"),
        Json::Num(n) => {
            if n.fract() == 0.0 && n.is_finite() && n.abs() < 1.8e19 {
                format!("integer `{}`", *n as i128)
            } else {
                format!("floating point `{n}`")
            }
        }
        Json::Str(s) => format!("string {s:?}"),
        Json::Arr(_) => "sequence".to_string(),
        Json::Obj(_) => "map".to_string(),
    }
}

fn invalid_type(v: &Json, exp: &str) -> String {
    format!("invalid type: {}, expected {exp}", unexpected(v))
}

fn as_string(v: &Json) -> Result<String, String> {
    v.as_str().map(str::to_string).ok_or_else(|| invalid_type(v, "a string"))
}

fn as_bool(v: &Json) -> Result<bool, String> {
    v.as_bool().ok_or_else(|| invalid_type(v, "a boolean"))
}

fn as_int(v: &Json, exp: &str, min: f64, max: f64) -> Result<i128, String> {
    match v {
        Json::Num(n) if n.fract() == 0.0 && n.is_finite() => {
            if *n < min || *n > max {
                Err(format!("invalid value: {}, expected {exp}", unexpected(v)))
            } else {
                Ok(*n as i128)
            }
        }
        _ => Err(invalid_type(v, exp)),
    }
}

fn as_u64(v: &Json) -> Result<u64, String> {
    as_int(v, "u64", 0.0, u64::MAX as f64).map(|n| n as u64)
}

fn as_usize(v: &Json) -> Result<usize, String> {
    as_int(v, "usize", 0.0, usize::MAX as f64).map(|n| n as usize)
}

fn as_i32(v: &Json) -> Result<i32, String> {
    as_int(v, "i32", i32::MIN as f64, i32::MAX as f64).map(|n| n as i32)
}

fn opt<T>(v: &Json, f: impl Fn(&Json) -> Result<T, String>) -> Result<Option<T>, String> {
    if matches!(v, Json::Null) {
        Ok(None)
    } else {
        f(v).map(Some)
    }
}

fn as_vec_string(v: &Json) -> Result<Vec<String>, String> {
    match v {
        Json::Arr(a) => a.iter().map(as_string).collect(),
        _ => Err(invalid_type(v, "a sequence")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SandboxPermissions {
    UseDefault,
    RequireEscalated,
    WithAdditionalPermissions,
}

fn as_sandbox_permissions(v: &Json) -> Result<SandboxPermissions, String> {
    match v.as_str() {
        Some("use_default") => Ok(SandboxPermissions::UseDefault),
        Some("require_escalated") => Ok(SandboxPermissions::RequireEscalated),
        Some("with_additional_permissions") => Ok(SandboxPermissions::WithAdditionalPermissions),
        Some(other) => Err(format!(
            "unknown variant `{other}`, expected one of `use_default`, `require_escalated`, `with_additional_permissions`"
        )),
        None => Err(invalid_type(v, "enum SandboxPermissions")),
    }
}

fn entries<'a>(args: &'a Json, strukt: &str) -> Result<&'a [(String, Json)], String> {
    match args {
        Json::Obj(m) => Ok(m),
        other => Err(format!("{PARSE_PREFIX}{}", invalid_type(other, &format!("struct {strukt}")))),
    }
}

#[derive(Debug, Default)]
struct ExecCommandArgs {
    cmd: String,
    workdir: Option<String>,
    shell: Option<String>,
    login: Option<bool>,
    tty: bool,
    yield_time_ms: u64,
    max_output_tokens: Option<usize>,
    sandbox_permissions: Option<SandboxPermissions>,
    justification: Option<String>,
    #[allow(dead_code)]
    prefix_rule: Option<Vec<String>>,
}

fn parse_exec_args(args: &Json) -> Result<ExecCommandArgs, String> {
    // Pass 1: `ExecCommandWorkdirArgs` (only `workdir`), as upstream parses it first.
    let m = entries(args, "ExecCommandWorkdirArgs")?;
    for (k, v) in m {
        if k == "workdir" {
            opt(v, as_string).map_err(|e| perr(e, args, Some(k)))?;
        }
    }
    // Pass 2: the full `ExecCommandArgs`, keys in document order like serde's map visitor.
    let mut out = ExecCommandArgs { yield_time_ms: DEFAULT_EXEC_YIELD_TIME_MS, ..Default::default() };
    let mut have_cmd = false;
    let step = |out: &mut ExecCommandArgs, have_cmd: &mut bool, k: &str, v: &Json| -> Result<(), String> {
        match k {
            "cmd" => {
                out.cmd = as_string(v)?;
                *have_cmd = true;
            }
            "workdir" => out.workdir = opt(v, as_string)?,
            "shell" => out.shell = opt(v, as_string)?,
            "login" => out.login = opt(v, as_bool)?,
            "tty" => out.tty = as_bool(v)?,
            "yield_time_ms" => out.yield_time_ms = as_u64(v)?,
            "timeout_ms" => {
                opt(v, as_u64)?;
            }
            "max_output_tokens" => out.max_output_tokens = opt(v, as_usize)?,
            "sandbox_permissions" => out.sandbox_permissions = opt(v, as_sandbox_permissions)?,
            "justification" => out.justification = opt(v, as_string)?,
            "prefix_rule" => out.prefix_rule = opt(v, as_vec_string)?,
            _ => {}
        }
        Ok(())
    };
    for (k, v) in m {
        step(&mut out, &mut have_cmd, k, v).map_err(|e| perr(e, args, Some(k)))?;
    }
    if !have_cmd {
        return Err(perr("missing field `cmd`".into(), args, None));
    }
    Ok(out)
}

struct WriteStdinArgs {
    chars: String,
    yield_time_ms: u64,
    max_output_tokens: Option<usize>,
}

fn parse_session_id(args: &Json) -> Result<i32, String> {
    let m = entries(args, "TerminalSessionArgs")?;
    let mut id = None;
    for (k, v) in m {
        if k == "session_id" {
            id = Some(as_i32(v).map_err(|e| perr(e, args, Some(k)))?);
        }
    }
    id.ok_or_else(|| perr("missing field `session_id`".into(), args, None))
}

fn parse_write_stdin_args(args: &Json) -> Result<WriteStdinArgs, String> {
    let m = entries(args, "WriteStdinArgs")?;
    let mut out = WriteStdinArgs { chars: String::new(), yield_time_ms: DEFAULT_WRITE_STDIN_YIELD_TIME_MS, max_output_tokens: None };
    for (k, v) in m {
        let r: Result<(), String> = match k.as_str() {
            "chars" => as_string(v).map(|s| out.chars = s),
            "yield_time_ms" => as_u64(v).map(|n| out.yield_time_ms = n),
            "max_output_tokens" => opt(v, as_usize).map(|n| out.max_output_tokens = n),
            _ => Ok(()),
        };
        r.map_err(|e| perr(e, args, Some(k)))?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Shell detection (shell-command/src/shell_detect.rs, core/src/shell.rs)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellType {
    Zsh,
    Bash,
    PowerShell,
    Sh,
    Cmd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    pub shell_type: ShellType,
    pub shell_path: PathBuf,
}

impl Shell {
    pub fn derive_exec_args(&self, command: &str, use_login_shell: bool) -> Vec<String> {
        let path = self.shell_path.to_string_lossy().to_string();
        match self.shell_type {
            ShellType::Zsh | ShellType::Bash | ShellType::Sh => {
                let arg = if use_login_shell { "-lc" } else { "-c" };
                vec![path, arg.to_string(), command.to_string()]
            }
            ShellType::PowerShell => {
                let mut args = vec![path];
                if !use_login_shell {
                    args.push("-NoProfile".to_string());
                }
                args.push("-Command".to_string());
                args.push(command.to_string());
                args
            }
            ShellType::Cmd => vec![path, "/c".to_string(), command.to_string()],
        }
    }
}

pub fn detect_shell_type(shell_path: &Path) -> Option<ShellType> {
    match shell_path.as_os_str().to_str() {
        Some("zsh") => Some(ShellType::Zsh),
        Some("sh") => Some(ShellType::Sh),
        Some("cmd") => Some(ShellType::Cmd),
        Some("bash") => Some(ShellType::Bash),
        Some("pwsh") => Some(ShellType::PowerShell),
        Some("powershell") => Some(ShellType::PowerShell),
        _ => {
            let stem = shell_path.file_stem()?;
            let stem_path = Path::new(stem);
            if stem_path != shell_path {
                return detect_shell_type(stem_path);
            }
            None
        }
    }
}

fn file_exists(path: &Path) -> Option<PathBuf> {
    if std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false) {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn which(binary: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(binary);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                    return Some(candidate);
                }
            }
            #[cfg(not(unix))]
            if meta.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn get_shell_path(shell_type: ShellType, binary: &str, fallback_paths: &[&str]) -> Option<PathBuf> {
    if let Some(default_shell_path) = get_user_shell_path() {
        if detect_shell_type(&default_shell_path) == Some(shell_type) && file_exists(&default_shell_path).is_some() {
            return Some(default_shell_path);
        }
    }
    if let Some(p) = which(binary) {
        return Some(p);
    }
    fallback_paths.iter().find_map(|p| file_exists(Path::new(p)))
}

fn get_shell(shell_type: ShellType) -> Option<Shell> {
    let path = match shell_type {
        ShellType::Zsh => get_shell_path(shell_type, "zsh", &["/bin/zsh"]),
        ShellType::Bash => get_shell_path(shell_type, "bash", &["/bin/bash", "/usr/bin/bash"]),
        ShellType::Sh => get_shell_path(shell_type, "sh", &["/bin/sh"]),
        ShellType::PowerShell => get_shell_path(shell_type, "pwsh", &["/usr/local/bin/pwsh"])
            .or_else(|| get_shell_path(shell_type, "powershell", &[])),
        ShellType::Cmd => get_shell_path(shell_type, "cmd", &[]),
    };
    path.map(|shell_path| Shell { shell_type, shell_path })
}

fn ultimate_fallback_shell() -> Shell {
    if cfg!(windows) {
        Shell { shell_type: ShellType::Cmd, shell_path: PathBuf::from("cmd.exe") }
    } else {
        Shell { shell_type: ShellType::Sh, shell_path: PathBuf::from("/bin/sh") }
    }
}

fn get_shell_by_model_provided_path(p: &Path) -> Shell {
    detect_shell_type(p).and_then(get_shell).unwrap_or_else(ultimate_fallback_shell)
}

pub fn default_user_shell() -> Shell {
    let user_default = get_user_shell_path().and_then(|s| detect_shell_type(&s)).and_then(get_shell);
    let with_fallback = if cfg!(target_os = "macos") {
        user_default.or_else(|| get_shell(ShellType::Zsh)).or_else(|| get_shell(ShellType::Bash))
    } else {
        user_default.or_else(|| get_shell(ShellType::Bash)).or_else(|| get_shell(ShellType::Zsh))
    };
    with_fallback.unwrap_or_else(ultimate_fallback_shell)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_user_shell_path() -> Option<PathBuf> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: getpwuid returns a pointer into static storage; we copy out under a lock.
    unsafe {
        let pw = sys::getpwuid(sys::getuid());
        if pw.is_null() || (*pw).pw_shell.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr((*pw).pw_shell);
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(s.to_bytes())))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn get_user_shell_path() -> Option<PathBuf> {
    std::env::var_os("SHELL").map(PathBuf::from)
}

// ---------------------------------------------------------------------------------------------
// libc FFI (unix)
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[allow(non_camel_case_types, dead_code)]
mod sys {
    use std::os::raw::{c_char, c_int, c_ulong};

    pub const O_RDWR: c_int = 2;
    pub const F_SETFD: c_int = 2;
    pub const FD_CLOEXEC: c_int = 1;
    pub const SIGHUP: c_int = 1;
    pub const SIGINT: c_int = 2;
    pub const SIGQUIT: c_int = 3;
    pub const SIGKILL: c_int = 9;
    pub const SIGALRM: c_int = 14;
    pub const SIGTERM: c_int = 15;
    pub const EPERM: i32 = 1;
    pub const ESRCH: i32 = 3;
    pub const EIO: i32 = 5;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod plat {
        pub const O_NOCTTY: i32 = 0o400;
        pub const TIOCSCTTY: u64 = 0x540E;
        pub const TIOCSWINSZ: u64 = 0x5414;
        pub const SIGCHLD: i32 = 17;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    mod plat {
        // macOS / BSD values.
        pub const O_NOCTTY: i32 = 0x20000;
        pub const TIOCSCTTY: u64 = 0x2000_7461;
        pub const TIOCSWINSZ: u64 = 0x8008_7467;
        pub const SIGCHLD: i32 = 20;
    }
    pub const O_NOCTTY: c_int = plat::O_NOCTTY;
    pub const TIOCSCTTY: c_ulong = plat::TIOCSCTTY as c_ulong;
    pub const TIOCSWINSZ: c_ulong = plat::TIOCSWINSZ as c_ulong;
    pub const SIGCHLD: c_int = plat::SIGCHLD;

    #[repr(C)]
    pub struct winsize {
        pub ws_row: u16,
        pub ws_col: u16,
        pub ws_xpixel: u16,
        pub ws_ypixel: u16,
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[repr(C)]
    pub struct passwd {
        pub pw_name: *mut c_char,
        pub pw_passwd: *mut c_char,
        pub pw_uid: u32,
        pub pw_gid: u32,
        pub pw_gecos: *mut c_char,
        pub pw_dir: *mut c_char,
        pub pw_shell: *mut c_char,
    }

    #[cfg(target_os = "macos")]
    #[repr(C)]
    pub struct passwd {
        pub pw_name: *mut c_char,
        pub pw_passwd: *mut c_char,
        pub pw_uid: u32,
        pub pw_gid: u32,
        pub pw_change: i64,
        pub pw_class: *mut c_char,
        pub pw_gecos: *mut c_char,
        pub pw_dir: *mut c_char,
        pub pw_shell: *mut c_char,
        pub pw_expire: i64,
    }

    extern "C" {
        pub fn posix_openpt(flags: c_int) -> c_int;
        pub fn grantpt(fd: c_int) -> c_int;
        pub fn unlockpt(fd: c_int) -> c_int;
        pub fn ptsname(fd: c_int) -> *mut c_char;
        pub fn setsid() -> c_int;
        pub fn setpgid(pid: c_int, pgid: c_int) -> c_int;
        pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        pub fn killpg(pgrp: c_int, sig: c_int) -> c_int;
        pub fn signal(signum: c_int, handler: usize) -> usize;
        pub fn getuid() -> u32;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub fn getpwuid(uid: u32) -> *mut passwd;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub fn prctl(option: c_int, ...) -> c_int;
    }

    pub const PR_SET_PDEATHSIG: c_int = 1;
}

// ---------------------------------------------------------------------------------------------
// Process (utils/pty pipe.rs / pty.rs, unified_exec/process.rs)
// ---------------------------------------------------------------------------------------------

struct State {
    pending: OutputBuffer,
    exit_code: Option<i32>,
    exited: bool,
    open_streams: usize,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Proc {
    pgid: i32,
    shared: Arc<Shared>,
    /// PTY master used for writes (tty only).
    stdin: Mutex<Option<std::fs::File>>,
    /// Serializes write_stdin/poll on one session (`interaction_lock`).
    interaction: Mutex<()>,
}

impl Proc {
    fn has_exited(&self) -> bool {
        self.shared.lock().exited
    }
    fn exit_code(&self) -> Option<i32> {
        self.shared.lock().exit_code
    }
    /// `terminate()`: SIGKILL the whole process group.
    fn terminate(&self) {
        #[cfg(unix)]
        unsafe {
            sys::killpg(self.pgid, sys::SIGKILL);
        }
    }
    fn interrupt(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        unsafe {
            if sys::killpg(self.pgid, sys::SIGINT) == -1 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(sys::ESRCH) {
                    return Err(err);
                }
            }
        }
        Ok(())
    }
    fn write(&self, data: &[u8]) -> std::io::Result<()> {
        let mut g = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(f) => {
                f.write_all(data)?;
                f.flush()
            }
            None => Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin closed")),
        }
    }

    /// Port of `collect_output_until_deadline`. `None` means aborted.
    fn collect_until(&self, deadline: Instant, abort: &AtomicBool) -> Option<OutputBuffer> {
        let mut collected = OutputBuffer::default();
        let mut post_exit_deadline: Option<Instant> = None;
        let mut st = self.shared.lock();
        loop {
            if abort.load(Ordering::Relaxed) {
                return None;
            }
            let drained = std::mem::take(&mut st.pending);
            if drained.total_bytes() == 0 {
                let exit_signal_received = st.exited;
                let closed = st.open_streams == 0;
                if exit_signal_received && closed {
                    break;
                }
                let now = Instant::now();
                let remaining = deadline.saturating_duration_since(now);
                if remaining.is_zero() {
                    break;
                }
                let wait = if exit_signal_received {
                    let close_wait_deadline = *post_exit_deadline.get_or_insert(now + remaining.min(POST_EXIT_CLOSE_WAIT_CAP));
                    let r = close_wait_deadline.saturating_duration_since(now);
                    if r.is_zero() {
                        break;
                    }
                    r
                } else {
                    remaining
                };
                st = self.shared.cv.wait_timeout(st, wait.min(ABORT_POLL)).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            drop(st);
            collected.push_buffer(drained);
            if Instant::now() >= deadline {
                return Some(collected);
            }
            st = self.shared.lock();
        }
        Some(collected)
    }

    /// Waits up to `EARLY_EXIT_GRACE_PERIOD` for the process to exit (`from_spawned`).
    fn wait_early_exit(&self, abort: &AtomicBool) {
        let end = Instant::now() + EARLY_EXIT_GRACE_PERIOD;
        let mut st = self.shared.lock();
        while !st.exited && !abort.load(Ordering::Relaxed) {
            let r = end.saturating_duration_since(Instant::now());
            if r.is_zero() {
                break;
            }
            st = self.shared.cv.wait_timeout(st, r.min(ABORT_POLL)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // Upstream `Drop for UnifiedExecProcess` terminates (kills the group) unless cleaned up.
        self.terminate();
    }
}

#[cfg(unix)]
fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        return code;
    }
    if let Some(sig) = status.signal() {
        return 128 + sig;
    }
    -1
}

#[cfg(unix)]
fn spawn_reader(shared: Arc<Shared>, mut r: impl Read + Send + 'static) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    shared.lock().pending.push_chunk(&buf[..n]);
                    shared.cv.notify_all();
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break, // EIO from a PTY master once the slave side is gone.
            }
        }
        shared.lock().open_streams -= 1;
        shared.cv.notify_all();
    });
}

#[cfg(unix)]
fn build_command(argv: &[String], cwd: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(cwd);
    let inherited: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    for k in inherited {
        if REMOVED_ENV_VARS.iter().any(|r| r.eq_ignore_ascii_case(&k)) {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in UNIFIED_EXEC_ENV {
        cmd.env(k, v);
    }
    cmd
}

#[cfg(unix)]
fn last_err() -> std::io::Error {
    std::io::Error::last_os_error()
}

#[cfg(unix)]
fn spawn_process(argv: &[String], cwd: &Path, tty: bool) -> std::io::Result<Arc<Proc>> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    if argv.is_empty() || argv[0].is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing program for pipe spawn"));
    }
    let mut cmd = build_command(argv, cwd);
    let shared = Arc::new(Shared {
        state: Mutex::new(State { pending: OutputBuffer::default(), exit_code: None, exited: false, open_streams: 0 }),
        cv: Condvar::new(),
    });
    let mut master_writer = None;
    let child = if tty {
        let (master, slave) = open_pty()?;
        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls in the child between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                for s in [sys::SIGCHLD, sys::SIGHUP, sys::SIGINT, sys::SIGQUIT, sys::SIGTERM, sys::SIGALRM] {
                    sys::signal(s, 0);
                }
                if sys::setsid() == -1 {
                    return Err(last_err());
                }
                if sys::ioctl(0, sys::TIOCSCTTY, 0 as std::os::raw::c_int) == -1 {
                    return Err(last_err());
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                sys::prctl(sys::PR_SET_PDEATHSIG, sys::SIGTERM as std::os::raw::c_ulong);
                Ok(())
            });
        }
        let child = cmd.spawn();
        drop(cmd); // closes our copies of the slave
        let child = child?;
        shared.lock().open_streams = 1;
        spawn_reader(Arc::clone(&shared), master.try_clone()?);
        master_writer = Some(master);
        child
    } else {
        // `spawn_process_no_stdin`: stdin is /dev/null; stdout+stderr piped; new session.
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: async-signal-safe calls only.
        unsafe {
            cmd.pre_exec(|| {
                if sys::setsid() == -1 {
                    let err = last_err();
                    if err.raw_os_error() != Some(sys::EPERM) || sys::setpgid(0, 0) == -1 {
                        return Err(last_err());
                    }
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                sys::prctl(sys::PR_SET_PDEATHSIG, sys::SIGTERM as std::os::raw::c_ulong);
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        shared.lock().open_streams = 2;
        spawn_reader(Arc::clone(&shared), child.stdout.take().expect("stdout piped"));
        spawn_reader(Arc::clone(&shared), child.stderr.take().expect("stderr piped"));
        child
    };
    let pgid = child.id() as i32;
    {
        let shared = Arc::clone(&shared);
        let mut child = child;
        std::thread::spawn(move || {
            let code = match child.wait() {
                Ok(status) => exit_code_from_status(status),
                Err(_) => -1,
            };
            let mut st = shared.lock();
            st.exit_code = Some(code);
            st.exited = true;
            drop(st);
            shared.cv.notify_all();
        });
    }
    Ok(Arc::new(Proc { pgid, shared, stdin: Mutex::new(master_writer), interaction: Mutex::new(()) }))
}

/// Minimal PTY: posix_openpt + grantpt + unlockpt + ptsname, 24x80 (`TerminalSize::default`).
#[cfg(unix)]
fn open_pty() -> std::io::Result<(std::fs::File, std::fs::File)> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    static PTSNAME_LOCK: Mutex<()> = Mutex::new(());
    // SAFETY: plain libc calls on a descriptor we own.
    unsafe {
        let fd = sys::posix_openpt(sys::O_RDWR | sys::O_NOCTTY);
        if fd < 0 {
            return Err(last_err());
        }
        let master = std::fs::File::from_raw_fd(fd);
        if sys::fcntl(fd, sys::F_SETFD, sys::FD_CLOEXEC) == -1 || sys::grantpt(fd) != 0 || sys::unlockpt(fd) != 0 {
            return Err(last_err());
        }
        let name = {
            let _g = PTSNAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let p = sys::ptsname(fd);
            if p.is_null() {
                return Err(last_err());
            }
            std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
        };
        let slave = std::fs::OpenOptions::new().read(true).write(true).custom_flags(sys::O_NOCTTY).open(&name)?;
        let ws = sys::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        sys::ioctl(slave.as_raw_fd(), sys::TIOCSWINSZ, &ws as *const sys::winsize);
        Ok((master, slave))
    }
}

#[cfg(not(unix))]
fn spawn_process(_argv: &[String], _cwd: &Path, _tty: bool) -> std::io::Result<Arc<Proc>> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "unified exec is only supported on unix in this port"))
}

// ---------------------------------------------------------------------------------------------
// Process store + tool handlers (process_manager.rs, handlers/unified_exec*)
// ---------------------------------------------------------------------------------------------

struct Entry {
    proc: Arc<Proc>,
    last_used: Instant,
    tty: bool,
}

#[derive(Default)]
struct Store {
    processes: HashMap<i32, Entry>,
    reserved_process_ids: HashSet<i32>,
}

impl Store {
    fn remove(&mut self, id: i32) -> Option<Entry> {
        self.reserved_process_ids.remove(&id);
        self.processes.remove(&id)
    }
}

enum Status {
    Alive(i32),
    Exited(Option<i32>, Option<Entry>),
    Unknown,
}

/// Process store for the codex-like `exec_command` / `write_stdin` tools.
pub struct Exec {
    store: Mutex<Store>,
    shell: Shell,
}

impl Default for Exec {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Exec {
    fn drop(&mut self) {
        self.close();
    }
}

fn aborted_exec_command(started: Instant) -> Result<Json, String> {
    let secs = started.elapsed().as_secs_f32().max(0.1);
    Err(format!("Wall time: {secs:.1} seconds\naborted by user"))
}

fn aborted_user(started: Instant) -> Result<Json, String> {
    let secs = started.elapsed().as_secs_f32().max(0.1);
    Err(format!("aborted by user after {secs:.1}s"))
}

fn exec_command_failed(debug_err: String) -> Result<Json, String> {
    let message = format!("exec_command failed: {debug_err}");
    Err(truncate_middle_chars(&message, EXEC_COMMAND_REJECTION_MAX_BYTES))
}

impl Exec {
    pub fn new() -> Exec {
        Exec { store: Mutex::new(Store::default()), shell: default_user_shell() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The session shell (`default_user_shell`).
    pub fn shell(&self) -> &Shell {
        &self.shell
    }

    /// Builds the argv exactly like upstream `get_command` (exposed for display).
    pub fn command_argv(&self, cmd: &str, shell: Option<&str>, login: Option<bool>) -> Result<Vec<String>, String> {
        let use_login_shell = match login {
            Some(true) if !ALLOW_LOGIN_SHELL => {
                return Err("login shell is disabled by config; omit `login` or set it to false.".to_string())
            }
            Some(v) => v,
            None => ALLOW_LOGIN_SHELL,
        };
        let shell = match shell {
            Some(requested) if detect_shell_type(Path::new(requested)) != Some(self.shell.shell_type) => {
                get_shell_by_model_provided_path(Path::new(requested))
            }
            _ => self.shell.clone(),
        };
        Ok(shell.derive_exec_args(cmd, use_login_shell))
    }

    fn allocate_process_id(&self) -> i32 {
        let mut store = self.lock();
        loop {
            let id = 1_000 + (mh_core::util::rand64() % 99_000) as i32; // random_range(1_000..100_000)
            if store.reserved_process_ids.insert(id) {
                return id;
            }
        }
    }

    fn release_process_id(&self, id: i32) {
        self.lock().remove(id);
    }

    fn refresh_process_state(&self, id: i32, expected: &Arc<Proc>) -> Status {
        let mut store = self.lock();
        let Some(entry) = store.processes.get(&id) else { return Status::Unknown };
        if !Arc::ptr_eq(&entry.proc, expected) {
            return Status::Unknown;
        }
        if entry.proc.has_exited() {
            let entry = store.remove(id);
            let code = entry.as_ref().and_then(|e| e.proc.exit_code());
            Status::Exited(code, entry)
        } else {
            Status::Alive(id)
        }
    }

    fn prune_processes_if_needed(store: &mut Store) -> Option<Entry> {
        if store.processes.len() < MAX_UNIFIED_EXEC_PROCESSES {
            return None;
        }
        let mut meta: Vec<(i32, Instant, bool)> =
            store.processes.iter().map(|(id, e)| (*id, e.last_used, e.proc.has_exited())).collect();
        let mut found_locked_exited = false;
        while let Some(id) = process_id_to_prune_from_meta(&meta) {
            let candidate = store.processes.get(&id).map(|e| Arc::clone(&e.proc));
            let candidate_exited = candidate.as_ref().map(|p| p.has_exited()).unwrap_or(false);
            if found_locked_exited && !candidate_exited {
                return None;
            }
            if let Some(p) = candidate.as_ref() {
                let unlocked = p.interaction.try_lock().is_ok();
                if unlocked {
                    return store.remove(id);
                }
            }
            found_locked_exited |= candidate_exited;
            meta.retain(|(m, _, _)| *m != id);
        }
        None
    }

    /// `exec_command`: args = the parsed JSON arguments. Returns (model-facing output, is_error).
    pub fn exec_command(&self, args: &Json, cwd: &Path, abort: &AtomicBool) -> Result<Json, String> {
        let started = Instant::now();
        let args = match parse_exec_args(args) {
            Ok(a) => a,
            Err(e) => return Err(e),
        };
        let cwd = match args.workdir.as_deref().filter(|w| !w.is_empty()) {
            Some(w) => cwd.join(w),
            None => cwd.to_path_buf(),
        };
        // resolve_sandbox_permissions
        if args.justification.is_some() && args.sandbox_permissions.is_none() {
            return Err("`justification` requires an explicit `sandbox_permissions`; use `sandbox_permissions: \"require_escalated\"` for unsandboxed execution, or omit `justification`.".to_string());
        }
        let argv = match self.command_argv(&args.cmd, args.shell.as_deref(), args.login) {
            Ok(a) => a,
            Err(e) => return Err(e),
        };
        // approval_policy = never: `prompt_is_rejected_by_policy(Never, false)` rejects overrides.
        if args.sandbox_permissions.unwrap_or(SandboxPermissions::UseDefault) != SandboxPermissions::UseDefault {
            return Err("approval policy is Never; reject command — you cannot ask for escalated permissions if the approval policy is Never".to_string());
        }
        if abort.load(Ordering::Relaxed) {
            return aborted_exec_command(started);
        }
        let process_id = self.allocate_process_id();
        let proc = match spawn_process(&argv, &cwd, args.tty) {
            Ok(p) => p,
            Err(e) => {
                self.release_process_id(process_id);
                // CreateProcess { message: format!("{:?}", ToolError::Rejected(err.to_string())) }
                let inner = format!("Rejected({:?})", format!("Failed to create unified exec process: {e}"));
                return exec_command_failed(format!("CreateProcess {{ message: {inner:?} }}"));
            }
        };
        proc.wait_early_exit(abort);
        let start = Instant::now();
        let process_stored = !proc.has_exited();
        if process_stored {
            let pruned = {
                let mut store = self.lock();
                let pruned = Self::prune_processes_if_needed(&mut store);
                store.processes.insert(process_id, Entry { proc: Arc::clone(&proc), last_used: start, tty: args.tty });
                pruned
            };
            if let Some(p) = pruned {
                p.proc.terminate();
            }
        }
        let yield_time_ms = args.yield_time_ms.clamp(MIN_YIELD_TIME_MS, MAX_YIELD_TIME_MS);
        let collected = match proc.collect_until(start + Duration::from_millis(yield_time_ms), abort) {
            Some(c) => c,
            None => {
                proc.terminate();
                self.release_process_id(process_id);
                return aborted_exec_command(started);
            }
        };
        let wall_time = start.elapsed();
        let original_token_count = usize::try_from(approx_tokens_from_byte_count(collected.total_bytes())).unwrap_or(usize::MAX);
        let raw_output = CapturedStream::from_buffer(&collected);
        let chunk_id = generate_chunk_id();
        let (response_process_id, exit_code) = if process_stored {
            match self.refresh_process_state(process_id, &proc) {
                Status::Alive(id) => (Some(id), None),
                Status::Exited(code, _entry) => (None, code),
                Status::Unknown => return exec_command_failed(format!("UnknownProcessId {{ process_id: {process_id} }}")),
            }
        } else {
            self.release_process_id(process_id);
            (None, proc.exit_code())
        };
        let out = ExecCommandToolOutput {
            chunk_id,
            wall_time,
            raw_output,
            max_output_tokens: args.max_output_tokens,
            process_id: response_process_id,
            exit_code,
            original_token_count: Some(original_token_count),
        };
        Ok(out.code_mode_result())
    }

    /// `write_stdin`: args = the parsed JSON arguments. Returns (model-facing output, is_error).
    pub fn write_stdin(&self, args: &Json, abort: &AtomicBool) -> Result<Json, String> {
        let started = Instant::now();
        let session_id = match parse_session_id(args) {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        let unknown = |id: i32| Err(format!("write_stdin failed: Unknown process id {id}"));
        let proc = match self.lock().processes.get(&session_id) {
            Some(e) => Arc::clone(&e.proc),
            None => return unknown(session_id),
        };
        let args = match parse_write_stdin_args(args) {
            Ok(a) => a,
            Err(e) => return Err(e),
        };
        let _interaction = proc.interaction.lock().unwrap_or_else(|e| e.into_inner());
        let tty = {
            let mut store = self.lock();
            match store.processes.get_mut(&session_id).filter(|e| Arc::ptr_eq(&e.proc, &proc)) {
                Some(e) => {
                    e.last_used = Instant::now();
                    e.tty
                }
                None => return unknown(session_id),
            }
        };
        let has_input = !args.chars.is_empty();
        if has_input && abort.load(Ordering::Relaxed) {
            return aborted_user(started);
        }
        if has_input {
            if !tty {
                if args.chars == INTERRUPT {
                    if let Err(e) = proc.interrupt() {
                        return Err(format!("write_stdin failed: Unified exec process failed: {e}"));
                    }
                } else {
                    return Err("write_stdin failed: stdin is closed for this session; rerun exec_command with tty=true to keep stdin open".to_string());
                }
            } else if proc.write(args.chars.as_bytes()).is_err() && !proc.has_exited() {
                return Err("write_stdin failed: failed to write to stdin".to_string());
            }
        }
        let yield_time_ms = {
            let t = args.yield_time_ms.max(MIN_YIELD_TIME_MS);
            if !has_input {
                t.clamp(MIN_EMPTY_YIELD_TIME_MS, MAX_WRITE_STDIN_YIELD_TIME_MS)
            } else {
                t.min(MAX_YIELD_TIME_MS)
            }
        };
        let start = Instant::now();
        let collected = match proc.collect_until(start + Duration::from_millis(yield_time_ms), abort) {
            Some(c) => c,
            None => {
                proc.terminate();
                let mut store = self.lock();
                if store.processes.get(&session_id).map(|e| Arc::ptr_eq(&e.proc, &proc)).unwrap_or(false) {
                    store.remove(session_id);
                }
                return aborted_user(started);
            }
        };
        let wall_time = start.elapsed();
        let original_token_count = usize::try_from(approx_tokens_from_byte_count(collected.total_bytes())).unwrap_or(usize::MAX);
        let raw_output = CapturedStream::from_buffer(&collected);
        let chunk_id = generate_chunk_id();
        let (process_id, exit_code) = match self.refresh_process_state(session_id, &proc) {
            Status::Alive(id) => (Some(id), None),
            Status::Exited(code, _entry) => (None, code),
            Status::Unknown => {
                if proc.has_exited() {
                    (None, proc.exit_code())
                } else {
                    return unknown(session_id);
                }
            }
        };
        let out = ExecCommandToolOutput {
            chunk_id,
            wall_time,
            raw_output,
            max_output_tokens: args.max_output_tokens,
            process_id,
            exit_code,
            original_token_count: Some(original_token_count),
        };
        Ok(out.code_mode_result())
    }

    /// Kill every running process (session end), like `terminate_all_processes`.
    pub fn close(&self) {
        let entries: Vec<Entry> = {
            let mut store = self.lock();
            store.reserved_process_ids.clear();
            store.processes.drain().map(|(_, e)| e).collect()
        };
        for e in entries {
            e.proc.terminate();
        }
    }

    /// Number of stored (yielded) sessions.
    pub fn session_count(&self) -> usize {
        self.lock().processes.len()
    }
}

/// Centralized pruning policy: protect the 8 most recently used; prefer exited, then LRU.
fn process_id_to_prune_from_meta(meta: &[(i32, Instant, bool)]) -> Option<i32> {
    if meta.is_empty() {
        return None;
    }
    let mut by_recency = meta.to_vec();
    by_recency.sort_by_key(|(_, last_used, _)| std::cmp::Reverse(*last_used));
    let protected: HashSet<i32> = by_recency.iter().take(8).map(|(id, _, _)| *id).collect();
    let mut lru = meta.to_vec();
    lru.sort_by_key(|(_, last_used, _)| *last_used);
    if let Some((id, _, _)) = lru.iter().find(|(id, _, exited)| !protected.contains(id) && *exited) {
        return Some(*id);
    }
    lru.into_iter().find(|(id, _, _)| !protected.contains(id)).map(|(id, _, _)| id)
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn j(s: &str) -> Json {
        Json::parse(s).unwrap()
    }
    fn no_abort() -> AtomicBool {
        AtomicBool::new(false)
    }
    fn tmp() -> PathBuf {
        std::env::temp_dir()
    }
    fn session_id(out: &str) -> i32 {
        let l = out.lines().find(|l| l.starts_with("Process running with session ID ")).expect(out);
        l["Process running with session ID ".len()..].parse().unwrap()
    }

    #[test]
    fn short_command_exits_with_exact_format() {
        let ex = Exec::new();
        let (out, err) = ex.exec_command(&j(r#"{"cmd":"printf 'hello world\\n'","login":false}"#), &tmp(), &no_abort());
        assert!(!err, "{out}");
        let lines: Vec<&str> = out.split('\n').collect();
        assert!(lines[0].starts_with("Chunk ID: "));
        let id = &lines[0]["Chunk ID: ".len()..];
        assert_eq!(id.len(), 6);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(lines[1].starts_with("Wall time: ") && lines[1].ends_with(" seconds"));
        let secs = &lines[1]["Wall time: ".len()..lines[1].len() - " seconds".len()];
        assert_eq!(secs.split('.').nth(1).unwrap().len(), 4);
        assert_eq!(
            lines[2..].join("\n"),
            "Process exited with code 0\nOriginal token count: 3\nOutput:\nhello world\n"
        );
        assert_eq!(ex.session_count(), 0);
    }

    #[test]
    fn default_login_shell_and_workdir() {
        let ex = Exec::new();
        let argv = ex.command_argv("cat hello.txt", None, None).unwrap();
        assert_eq!(argv[1], "-lc");
        assert_eq!(argv[2], "cat hello.txt");
        assert_eq!(ex.command_argv("x", None, Some(false)).unwrap()[1], "-c");
        let sh = ex.command_argv("x", Some("/bin/sh"), Some(false)).unwrap();
        assert_eq!(detect_shell_type(Path::new(&sh[0])), Some(ShellType::Sh));

        let dir = std::env::temp_dir().join(format!("mh-exec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "hello world\n").unwrap();
        let (out, err) = ex.exec_command(&j(&format!(r#"{{"cmd":"cat hello.txt","workdir":"{}"}}"#, dir.display())), &tmp(), &no_abort());
        assert!(!err, "{out}");
        assert!(out.ends_with("Process exited with code 0\nOriginal token count: 3\nOutput:\nhello world\n"), "{out}");
    }

    #[test]
    fn exit_code_stderr_merge_and_env() {
        let ex = Exec::new();
        let (out, _) = ex.exec_command(&j(r#"{"cmd":"echo a; echo b 1>&2; exit 3","login":false}"#), &tmp(), &no_abort());
        assert!(out.contains("Process exited with code 3\n"), "{out}");
        assert!(out.contains("a\n") && out.contains("b\n"), "{out}");
        let (out, _) = ex.exec_command(
            &j(r#"{"cmd":"echo \"$PAGER|$NO_COLOR|$TERM|$GIT_PAGER|$CODEX_CI|$LC_ALL\"","login":false}"#),
            &tmp(),
            &no_abort(),
        );
        assert!(out.ends_with("Output:\ncat|1|dumb|cat|1|C.UTF-8\n"), "{out}");
    }

    #[test]
    fn long_command_yields_then_poll_until_exit() {
        let ex = Exec::new();
        let (out, err) = ex.exec_command(
            &j(r#"{"cmd":"echo start; sleep 1; echo done","login":false,"yield_time_ms":250}"#),
            &tmp(),
            &no_abort(),
        );
        assert!(!err, "{out}");
        assert!(!out.contains("Process exited"), "{out}");
        assert!(out.ends_with("Output:\nstart\n"), "{out}");
        let id = session_id(&out);
        assert!((1_000..100_000).contains(&id));
        assert_eq!(ex.session_count(), 1);
        let t = Instant::now();
        let (out, err) = ex.write_stdin(&j(&format!(r#"{{"session_id":{id}}}"#)), &no_abort());
        assert!(!err, "{out}");
        assert!(t.elapsed() < Duration::from_secs(4), "empty poll should end at exit");
        assert!(out.contains("Process exited with code 0\n"), "{out}");
        assert!(out.ends_with("Output:\ndone\n"), "{out}");
        assert_eq!(ex.session_count(), 0);
        let (out, err) = ex.write_stdin(&j(&format!(r#"{{"session_id":{id}}}"#)), &no_abort());
        assert!(err);
        assert_eq!(out, format!("write_stdin failed: Unknown process id {id}"));
    }

    #[test]
    fn unknown_session_and_parse_errors() {
        let ex = Exec::new();
        assert_eq!(
            ex.write_stdin(&j(r#"{"session_id":424242}"#), &no_abort()),
            ("write_stdin failed: Unknown process id 424242".to_string(), true)
        );
        assert_eq!(
            ex.write_stdin(&j(r#"{"chars":"x"}"#), &no_abort()).0,
            "failed to parse function arguments: missing field `session_id`"
        );
        assert_eq!(
            ex.exec_command(&j(r#"{"workdir":"/"}"#), &tmp(), &no_abort()).0,
            "failed to parse function arguments: missing field `cmd`"
        );
        assert_eq!(
            ex.exec_command(&j(r#"{"cmd":"true","yield_time_ms":"x"}"#), &tmp(), &no_abort()).0,
            "failed to parse function arguments: invalid type: string \"x\", expected u64"
        );
        assert_eq!(
            ex.exec_command(&j(r#"{"cmd":"true","justification":"j"}"#), &tmp(), &no_abort()).0,
            "`justification` requires an explicit `sandbox_permissions`; use `sandbox_permissions: \"require_escalated\"` for unsandboxed execution, or omit `justification`."
        );
        assert_eq!(
            ex.exec_command(&j(r#"{"cmd":"true","sandbox_permissions":"require_escalated"}"#), &tmp(), &no_abort()).0,
            "approval policy is Never; reject command — you cannot ask for escalated permissions if the approval policy is Never"
        );
        let (out, err) = ex.exec_command(&j(r#"{"cmd":"true","workdir":"/definitely/not/here"}"#), &tmp(), &no_abort());
        assert!(err);
        assert!(out.starts_with("exec_command failed: CreateProcess { message: \"Rejected(\\\"Failed to create unified exec process: "), "{out}");
    }

    #[test]
    fn non_tty_stdin_closed_and_interrupt() {
        let ex = Exec::new();
        let (out, _) = ex.exec_command(&j(r#"{"cmd":"sleep 30","login":false,"yield_time_ms":250}"#), &tmp(), &no_abort());
        let id = session_id(&out);
        let (out, err) = ex.write_stdin(&j(&format!(r#"{{"session_id":{id},"chars":"hi\n"}}"#)), &no_abort());
        assert!(err);
        assert_eq!(out, "write_stdin failed: stdin is closed for this session; rerun exec_command with tty=true to keep stdin open");
        let (out, err) = ex.write_stdin(&j(&format!(r#"{{"session_id":{id},"chars":"\u0003"}}"#)), &no_abort());
        assert!(!err, "{out}");
        assert!(out.contains("Process exited with code 130\n"), "{out}");
    }

    #[test]
    fn truncation_formats() {
        let ex = Exec::new();
        let (out, _) = ex.exec_command(&j(r#"{"cmd":"seq 1 2000","login":false,"max_output_tokens":10}"#), &tmp(), &no_abort());
        // seq 1 2000 = 8893 bytes → 2224 tokens; 10 tokens = 40 bytes kept (20 head + 20 tail); removed = ceil((8893-40)/4) = 2214.
        assert!(out.contains("Original token count: 2224\nOutput:\nWarning: truncated output (original token count: 2224)\nTotal output lines: 2000\n\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10…2214 tokens truncated…1997\n1998\n1999\n2000\n"), "{out}");

        // Pure-function checks.
        assert_eq!(truncate_text("abcdefghij", TruncationPolicy::Tokens(1)), "ab…2 tokens truncated…ij");
        assert_eq!(formatted_truncate_text("short", TruncationPolicy::Tokens(10)), "short");
        assert_eq!(truncate_middle_chars("abcdefghij", 4), "ab…6 chars truncated…ij");
        let mut b: HeadTailBuffer<8> = HeadTailBuffer::default();
        b.push_chunk(b"0123456789AB");
        assert_eq!(b.omitted_bytes(), 4);
        assert_eq!(b.to_bytes_with_omission_marker(), b"0123\n... 4 bytes omitted ...\n89AB".to_vec());
        let cs = CapturedStream::from_buffer(&b);
        assert_eq!(cs.render(TruncationPolicy::Tokens(100), Some(3)), "0123\n... 4 bytes omitted ...\n89AB");
        let cs2 = CapturedStream { text: "x".repeat(100), omitted_bytes: 7 };
        assert!(cs2.render(TruncationPolicy::Tokens(5), Some(99)).starts_with("Warning: truncated output (original token count: 99)\n... 7 bytes omitted ...\n\nxxxxxxxxxx…"));
        let mut c: HeadTailBuffer<8> = HeadTailBuffer::default();
        let mut p1: HeadTailBuffer<8> = HeadTailBuffer::default();
        p1.push_chunk(b"abc");
        let mut p2: HeadTailBuffer<8> = HeadTailBuffer::default();
        p2.push_chunk(b"defghijk");
        c.push_buffer(p1);
        c.push_buffer(p2);
        let mut whole: HeadTailBuffer<8> = HeadTailBuffer::default();
        whole.push_chunk(b"abcdefghijk");
        assert_eq!(c, whole);
    }

    #[test]
    fn tty_session_echo_and_eof() {
        let ex = Exec::new();
        let (out, err) = ex.exec_command(&j(r#"{"cmd":"[ -t 0 ] && echo isatty; cat","login":false,"tty":true,"yield_time_ms":500}"#), &tmp(), &no_abort());
        assert!(!err, "{out}");
        assert!(out.contains("isatty"), "{out}");
        let id = session_id(&out);
        let (out, err) = ex.write_stdin(&j(&format!(r#"{{"session_id":{id},"chars":"hello\n","yield_time_ms":500}}"#)), &no_abort());
        assert!(!err, "{out}");
        assert!(out.contains("hello"), "{out}");
        assert!(out.contains(&format!("Process running with session ID {id}")), "{out}");
        let (out, err) = ex.write_stdin(&j(&format!(r#"{{"session_id":{id},"chars":"\u0004","yield_time_ms":2000}}"#)), &no_abort());
        assert!(!err, "{out}");
        assert!(out.contains("Process exited with code 0\n"), "{out}");
    }

    #[test]
    fn abort_kills_quickly() {
        let ex = Exec::new();
        let abort = Arc::new(AtomicBool::new(false));
        let a2 = Arc::clone(&abort);
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            a2.store(true, Ordering::Relaxed);
        });
        let t = Instant::now();
        let (out, err) = ex.exec_command(&j(r#"{"cmd":"sleep 20","login":false,"yield_time_ms":20000}"#), &tmp(), &abort);
        h.join().unwrap();
        assert!(err);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(out.starts_with("Wall time: ") && out.ends_with(" seconds\naborted by user"), "{out}");
        assert_eq!(ex.session_count(), 0);
    }

    #[test]
    fn close_kills_sessions() {
        let ex = Exec::new();
        let (out, _) = ex.exec_command(&j(r#"{"cmd":"sleep 30","login":false,"yield_time_ms":250}"#), &tmp(), &no_abort());
        let id = session_id(&out);
        let pid_proc = Arc::clone(&ex.lock().processes.get(&id).unwrap().proc);
        ex.close();
        assert_eq!(ex.session_count(), 0);
        let t = Instant::now();
        while !pid_proc.has_exited() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pid_proc.exit_code(), Some(128 + 9));
    }

    #[test]
    fn prune_policy() {
        let now = Instant::now();
        let meta: Vec<(i32, Instant, bool)> = (0..10).map(|i| (i, now + Duration::from_millis(i as u64), i == 5)).collect();
        // 8 most recent (2..=9) protected; among unprotected (0,1) none exited → LRU 0.
        assert_eq!(process_id_to_prune_from_meta(&meta), Some(0));
        let meta: Vec<(i32, Instant, bool)> = (0..10).map(|i| (i, now + Duration::from_millis(i as u64), i == 1)).collect();
        assert_eq!(process_id_to_prune_from_meta(&meta), Some(1));
    }
}
