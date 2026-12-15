//! Zero-dependency port of the Codex `apply_patch` tool (std only, synchronous).
//!
//! # Provenance
//!
//! Ported from openai/codex, tag `rust-v0.177.4`,
//! commit `50c90d2e9294930c2a5ee77eb106498f1e2a096e`, licensed under the
//! Apache License, Version 2.0 (<http://www.apache.org/licenses/LICENSE-2.0>).
//! Copyright OpenAI. This file is a derivative work; changes are listed below.
//!
//! Source files this module was derived from:
//!
//! - `codex-rs/apply-patch/src/parser.rs`          (boundary checks, lenient heredoc mode, errors)
//! - `codex-rs/apply-patch/src/streaming_parser.rs` (the line state machine `parse_patch` runs)
//! - `codex-rs/apply-patch/src/seek_sequence.rs`   (exact -> rstrip -> trim -> unicode-normalised)
//! - `codex-rs/apply-patch/src/file_update.rs`     (`compute_replacements`)
//! - `codex-rs/apply-patch/src/text_file.rs`       (line-ending preserving `SourceFile`)
//! - `codex-rs/apply-patch/src/lib.rs`             (`apply_patch`, `apply_hunks_to_files`, `print_summary`)
//! - `codex-rs/apply-patch/src/invocation.rs`      (`verify_apply_patch_args`)
//! - `codex-rs/core/src/tools/handlers/apply_patch.rs`, `core/src/tools/runtimes/apply_patch.rs`,
//!   `core/src/tools/events.rs` (`ToolEmitter::finish`), `core/src/tools/mod.rs`
//!   (`format_exec_output_for_model`), `core/src/safety.rs` (`assess_patch_safety`'s empty-patch
//!   rejection), `core/src/tools/parallel.rs` (`failure_response`): the model-visible text.
//!
//! # Model-visible output (what `run` returns), as in upstream
//!
//! 1. Parse error or verification error (missing file, context not found, duplicate target, ...):
//!    `apply_patch verification failed: {err}` with **no** exit-code header, success=false.
//!    `{err}` is `invalid patch: {msg}`, `invalid hunk at line {n}, {msg}`, an I/O error
//!    `{context}: {io error}` or a replacement error such as
//!    `Failed to find expected lines in {abs path}:\n{old lines}`.
//! 2. A patch with zero hunks: `patch rejected: empty patch`, success=false.
//! 3. Otherwise the patch is executed and the result is formatted like an exec result:
//!    `Exit code: {0|1}\nWall time: {secs} seconds\nOutput:\n{stdout}{stderr}`.
//!    On success stdout is `Success. Updated the following files:\n` followed by
//!    `A path`, `M path`, `D path` lines (adds, then modifies, then deletes; the path is spelled
//!    exactly as in the patch, the move *destination* for moves). On failure (exit code 1,
//!    success=false) stdout is empty and stderr is the error line plus `\n`.
//!    `{secs}` is the measured wall time of the apply step rounded to one decimal as an `f32`
//!    and printed with `Display`, so it is `0`, `0.1`, `1.2`, `3` ... (no trailing `.0`).
//!
//! # Differences from upstream
//!
//! Intentional / structural:
//! - No sandboxing, approval flow, permission/writable-root checks, hooks (PreToolUse /
//!   PostToolUse), telemetry, turn-diff tracking or `AppliedPatchDelta` bookkeeping.
//!   Every patch that verifies is applied directly with `std::fs` (symlinks followed, i.e.
//!   upstream's `follow_symlinks: true` path).
//! - No exec-server `ExecutorFileSystem` / `PathUri` abstraction. Paths are joined to `cwd` and
//!   lexically normalised (`.`/`..`/empty components) the way `PathUri::join` does; error
//!   messages show that absolute path via `Path::display()` (upstream:
//!   `inferred_native_path_string()`, identical for POSIX paths). Windows drive/UNC special
//!   cases of `PathUri` are not reproduced.
//! - No streaming parser API (`StreamingPatchParser::push_delta`) and no `PatchApplyUpdated`
//!   progress events; the same line state machine is run once over the whole input.
//! - No shell-command interception (`maybe_parse_apply_patch`: `bash -lc "apply_patch <<EOF"`,
//!   `cd x && ...`, tree-sitter) — only the freeform custom-tool input is handled. The lenient
//!   `<<EOF ... EOF` heredoc stripping of `parse_patch` *is* ported.
//! - `*** Environment ID: <id>` is parsed and validated (empty / duplicated is an error, as
//!   upstream) but otherwise ignored; upstream would route to / reject unknown environments
//!   (`unknown turn environment id ...`).
//! - No unified diff generation (`similar` crate) — upstream only uses it for UI events.
//! - Output truncation (`truncate_text` with the model's truncation policy) is not applied;
//!   apply_patch output is a short summary so it is practically never hit.
//! - The 512 MiB read limit and the "not a file" check of the local filesystem are kept; the
//!   Windows `SECURITY_IDENTIFICATION` open flag and the "is disk file" check are not.
//! - A path containing NUL is reported as `'{path}' is invalid on '{os}'` for relative and
//!   absolute paths alike (upstream turns absolute ones into an opaque URI that fails later).

use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Apply a codex-format patch (the freeform `input` of the apply_patch custom tool) relative to `cwd`.
/// Returns (model-facing output text exactly as codex puts it in custom_tool_call_output, success).
pub fn run(input: &str, cwd: &Path) -> (String, bool) {
    let cwd = absolute_cwd(cwd);
    // Handler: `prepare_patch_request` -> parse_patch -> verify_apply_patch_args.
    let args = match parse_patch(input) {
        Ok(args) => args,
        Err(err) => return (format!("apply_patch verification failed: {err}"), false),
    };
    if let Err(err) = verify_patch(&args, &cwd) {
        return (format!("apply_patch verification failed: {err}"), false);
    }
    // safety.rs: assess_patch_safety rejects an empty action.
    if args.hunks.is_empty() {
        return ("patch rejected: empty patch".to_string(), false);
    }
    // runtimes/apply_patch.rs: run apply_patch on the normalised patch text and wrap the
    // captured stdout/stderr as an exec output.
    let started_at = Instant::now();
    let (stdout, stderr, ok) = apply(&args.patch, &cwd);
    let exit_code = if ok { 0 } else { 1 };
    let text = format_exec_output_for_model(exit_code, started_at.elapsed(), &format!("{stdout}{stderr}"));
    (text, ok)
}

/// `core/src/tools/mod.rs::format_exec_output_for_model` (without truncation).
pub fn format_exec_output_for_model(exit_code: i32, duration: Duration, content: &str) -> String {
    // round to 1 decimal place
    let duration_seconds = ((duration.as_secs_f32()) * 10.0).round() / 10.0;
    let sections = [
        format!("Exit code: {exit_code}"),
        format!("Wall time: {duration_seconds} seconds"),
        "Output:".to_string(),
        content.to_string(),
    ];
    sections.join("\n")
}

/// Port of `codex_apply_patch::apply_patch`: parse + apply, returning `(stdout, stderr, ok)`
/// exactly as the library writes them. No verification pass (this is what the standalone
/// `apply_patch` executable does).
pub fn apply(patch: &str, cwd: &Path) -> (String, String, bool) {
    let cwd = absolute_cwd(cwd);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let hunks = match parse_patch(patch) {
        Ok(args) => args.hunks,
        Err(ParseError::InvalidPatchError(message)) => {
            stderr.push_str(&format!("Invalid patch: {message}\n"));
            return (stdout, stderr, false);
        }
        Err(ParseError::InvalidHunkError { message, line_number }) => {
            stderr.push_str(&format!("Invalid patch hunk on line {line_number}: {message}\n"));
            return (stdout, stderr, false);
        }
    };
    match apply_hunks_to_files(&hunks, &cwd) {
        Ok(affected) => {
            print_summary(&affected, &mut stdout);
            (stdout, stderr, true)
        }
        Err(msg) => {
            stderr.push_str(&msg);
            stderr.push('\n');
            (stdout, stderr, false)
        }
    }
}

// ---------------------------------------------------------------------------
// Parser (parser.rs + streaming_parser.rs)
// ---------------------------------------------------------------------------

const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
const END_PATCH_MARKER: &str = "*** End Patch";
const ADD_FILE_MARKER: &str = "*** Add File: ";
const DELETE_FILE_MARKER: &str = "*** Delete File: ";
const UPDATE_FILE_MARKER: &str = "*** Update File: ";
const MOVE_TO_MARKER: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const CHANGE_CONTEXT_MARKER: &str = "@@ ";
const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";
const ENVIRONMENT_ID_MARKER: &str = "*** Environment ID:";

/// Upstream parses leniently for all models (`PARSE_IN_STRICT_MODE = false`).
const PARSE_IN_STRICT_MODE: bool = false;

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum ParseError {
    InvalidPatchError(String),
    InvalidHunkError { message: String, line_number: usize },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::InvalidPatchError(msg) => write!(f, "invalid patch: {msg}"),
            ParseError::InvalidHunkError { message, line_number } => {
                write!(f, "invalid hunk at line {line_number}, {message}")
            }
        }
    }
}

impl std::error::Error for ParseError {}

use ParseError::{InvalidHunkError, InvalidPatchError};

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Hunk {
    AddFile { path: PathBuf, contents: String },
    DeleteFile { path: PathBuf },
    UpdateFile { path: PathBuf, move_path: Option<PathBuf>, chunks: Vec<UpdateFileChunk> },
}

impl Hunk {
    /// The path affected by this hunk, using the move destination for rename hunks
    /// (what the success summary prints).
    pub fn path(&self) -> &Path {
        match self {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => path,
            Hunk::UpdateFile { path, move_path, .. } => move_path.as_deref().unwrap_or(path),
        }
    }

    fn source_path(&self) -> &Path {
        match self {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } | Hunk::UpdateFile { path, .. } => path,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct UpdateFileChunk {
    /// A single line of context used to narrow down the position of the chunk.
    pub change_context: Option<String>,
    /// A contiguous block of lines that should be replaced with `new_lines`.
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    /// Index pairs (old, new) of lines parsed as context lines.
    pub context_line_indices: Vec<(usize, usize)>,
    /// If true, `old_lines` must occur at the end of the source file.
    pub is_end_of_file: bool,
}

impl UpdateFileChunk {
    fn push_context_line(&mut self, line: String) {
        self.context_line_indices.push((self.old_lines.len(), self.new_lines.len()));
        self.old_lines.push(line.clone());
        self.new_lines.push(line);
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ApplyPatchArgs {
    /// The normalised patch text (heredoc wrapper removed, trimmed, lines joined by `\n`).
    pub patch: String,
    pub hunks: Vec<Hunk>,
    pub environment_id: Option<String>,
}

/// `parser.rs::parse_patch` (lenient mode).
pub fn parse_patch(patch: &str) -> Result<ApplyPatchArgs, ParseError> {
    parse_patch_text(patch, PARSE_IN_STRICT_MODE)
}

fn parse_patch_text(patch: &str, strict: bool) -> Result<ApplyPatchArgs, ParseError> {
    let lines: Vec<&str> = patch.trim().lines().collect();
    let patch_lines = if strict {
        check_patch_boundaries_strict(&lines)?
    } else {
        check_patch_boundaries_lenient(&lines)?
    };
    let patch = patch_lines.join("\n");
    let mut parser = Parser::default();
    // StreamingPatchParser::push_delta + finish over the joined text.
    let mut segments: Vec<&str> = patch.split('\n').collect();
    let remainder = segments.pop().unwrap_or("");
    for seg in segments {
        let line = seg.strip_suffix('\r').unwrap_or(seg);
        parser.line_number += 1;
        parser.process_line(line)?;
    }
    parser.finish(remainder)?;
    Ok(ApplyPatchArgs { hunks: parser.hunks, patch, environment_id: parser.environment_id })
}

fn check_patch_boundaries_strict<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], ParseError> {
    let (first_line, last_line) = match lines {
        [] => (None, None),
        [first] => (Some(first), Some(first)),
        [first, .., last] => (Some(first), Some(last)),
    };
    check_start_and_end_lines_strict(first_line, last_line)?;
    Ok(lines)
}

/// Lenient mode: also accept the patch wrapped in `<<EOF` / `<<'EOF'` / `<<"EOF"` ... `EOF`.
fn check_patch_boundaries_lenient<'a>(original_lines: &'a [&'a str]) -> Result<&'a [&'a str], ParseError> {
    let original_parse_error = match check_patch_boundaries_strict(original_lines) {
        Ok(lines) => return Ok(lines),
        Err(e) => e,
    };
    match original_lines {
        [first, .., last] => {
            if (*first == "<<EOF" || *first == "<<'EOF'" || *first == "<<\"EOF\"")
                && last.ends_with("EOF")
                && original_lines.len() >= 4
            {
                let inner_lines = &original_lines[1..original_lines.len() - 1];
                check_patch_boundaries_strict(inner_lines)
            } else {
                Err(original_parse_error)
            }
        }
        _ => Err(original_parse_error),
    }
}

fn check_start_and_end_lines_strict(first_line: Option<&&str>, last_line: Option<&&str>) -> Result<(), ParseError> {
    let first_line = first_line.map(|line| line.trim());
    let last_line = last_line.map(|line| line.trim());
    match (first_line, last_line) {
        (Some(first), Some(last)) if first == BEGIN_PATCH_MARKER && last == END_PATCH_MARKER => Ok(()),
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(InvalidPatchError(String::from(
            "The first line of the patch must be '*** Begin Patch'",
        ))),
        _ => Err(InvalidPatchError(String::from("The last line of the patch must be '*** End Patch'"))),
    }
}

#[derive(Debug, Default, Clone, Copy)]
enum Mode {
    #[default]
    NotStarted,
    StartedPatch,
    AddFile,
    DeleteFile,
    UpdateFile { hunk_line_number: usize },
    EndedPatch,
}

#[derive(Debug, Default)]
struct Parser {
    mode: Mode,
    hunks: Vec<Hunk>,
    environment_id: Option<String>,
    line_number: usize,
}

fn invalid_hunk_header(trimmed: &str, line_number: usize) -> ParseError {
    InvalidHunkError {
        message: format!(
            "'{trimmed}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
        ),
        line_number,
    }
}

fn unexpected_update_line(line: &str, line_number: usize) -> ParseError {
    InvalidHunkError {
        message: format!(
            "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
        ),
        line_number,
    }
}

fn expected_context_marker(line: &str, line_number: usize) -> ParseError {
    InvalidHunkError {
        message: format!("Expected update hunk to start with a @@ context marker, got: '{line}'"),
        line_number,
    }
}

fn chunk_is_blank(chunk: &UpdateFileChunk) -> bool {
    chunk.old_lines.is_empty() && chunk.new_lines.is_empty()
}

impl Parser {
    fn ensure_update_hunk_is_not_empty(&self, line: &str) -> Result<(), ParseError> {
        if let Some(Hunk::UpdateFile { path, chunks, .. }) = self.hunks.last() {
            if chunks.is_empty() {
                if let Mode::UpdateFile { hunk_line_number } = self.mode {
                    return Err(InvalidHunkError {
                        message: format!("Update file hunk for path '{}' is empty", path.display()),
                        line_number: hunk_line_number,
                    });
                }
            }
            if chunks.last().is_some_and(chunk_is_blank) {
                if line == END_PATCH_MARKER {
                    return Err(InvalidHunkError {
                        message: "Update hunk does not contain any lines".to_string(),
                        line_number: self.line_number,
                    });
                }
                return Err(unexpected_update_line(line, self.line_number));
            }
        }
        Ok(())
    }

    fn handle_hunk_headers_and_end_patch(&mut self, trimmed: &str) -> Result<bool, ParseError> {
        if matches!(self.mode, Mode::StartedPatch) {
            if let Some(environment_id) = trimmed.strip_prefix(ENVIRONMENT_ID_MARKER) {
                if self.environment_id.is_some() {
                    return Err(InvalidPatchError(
                        "apply_patch environment_id cannot be specified more than once".to_string(),
                    ));
                }
                let environment_id = environment_id.trim();
                if environment_id.is_empty() {
                    return Err(InvalidPatchError("apply_patch environment_id cannot be empty".to_string()));
                }
                self.environment_id = Some(environment_id.to_string());
                return Ok(true);
            }
        }
        if trimmed == END_PATCH_MARKER {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.mode = Mode::EndedPatch;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(ADD_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.hunks.push(Hunk::AddFile { path: PathBuf::from(path), contents: String::new() });
            self.mode = Mode::AddFile;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(DELETE_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.hunks.push(Hunk::DeleteFile { path: PathBuf::from(path) });
            self.mode = Mode::DeleteFile;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(UPDATE_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.hunks.push(Hunk::UpdateFile { path: PathBuf::from(path), move_path: None, chunks: Vec::new() });
            self.mode = Mode::UpdateFile { hunk_line_number: self.line_number };
            return Ok(true);
        }
        Ok(false)
    }

    /// `StreamingPatchParser::finish` with the unterminated final line.
    fn finish(&mut self, line: &str) -> Result<(), ParseError> {
        if !line.is_empty() {
            self.line_number += 1;
            if line.trim() == END_PATCH_MARKER {
                self.ensure_update_hunk_is_not_empty(line.trim())?;
                self.mode = Mode::EndedPatch;
            } else {
                self.process_line(line)?;
            }
        }
        if !matches!(self.mode, Mode::EndedPatch) {
            return Err(InvalidPatchError("The last line of the patch must be '*** End Patch'".to_string()));
        }
        Ok(())
    }

    fn process_line(&mut self, line: &str) -> Result<(), ParseError> {
        let trimmed = line.trim();
        let line_number = self.line_number;
        match self.mode {
            Mode::NotStarted => {
                if trimmed == BEGIN_PATCH_MARKER {
                    self.mode = Mode::StartedPatch;
                    return Ok(());
                }
                Err(InvalidPatchError("The first line of the patch must be '*** Begin Patch'".to_string()))
            }
            Mode::StartedPatch | Mode::DeleteFile => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                Err(invalid_hunk_header(trimmed, line_number))
            }
            Mode::AddFile => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                if let Some(line_to_add) = line.strip_prefix('+') {
                    if let Some(Hunk::AddFile { contents, .. }) = self.hunks.last_mut() {
                        contents.push_str(line_to_add);
                        contents.push('\n');
                        return Ok(());
                    }
                }
                Err(invalid_hunk_header(trimmed, line_number))
            }
            Mode::UpdateFile { .. } => {
                let update_line = line.trim_end();
                if self.handle_hunk_headers_and_end_patch(update_line)? {
                    return Ok(());
                }
                if let Some(Hunk::UpdateFile { move_path, chunks, .. }) = self.hunks.last_mut() {
                    if chunks.last().is_some_and(|chunk| chunk.is_end_of_file) {
                        if update_line.is_empty() {
                            return Ok(());
                        }
                        if update_line != EMPTY_CHANGE_CONTEXT_MARKER && !update_line.starts_with(CHANGE_CONTEXT_MARKER) {
                            return Err(expected_context_marker(line, line_number));
                        }
                    }

                    if chunks.is_empty() && move_path.is_none() {
                        if let Some(move_to_path) = update_line.strip_prefix(MOVE_TO_MARKER) {
                            *move_path = Some(PathBuf::from(move_to_path));
                            return Ok(());
                        }
                    }

                    if (update_line == EMPTY_CHANGE_CONTEXT_MARKER || update_line.starts_with(CHANGE_CONTEXT_MARKER))
                        && chunks.last().is_some_and(chunk_is_blank)
                    {
                        return Err(unexpected_update_line(line, line_number));
                    }

                    if update_line == EMPTY_CHANGE_CONTEXT_MARKER {
                        chunks.push(UpdateFileChunk::default());
                        return Ok(());
                    }

                    if let Some(change_context) = update_line.strip_prefix(CHANGE_CONTEXT_MARKER) {
                        chunks.push(UpdateFileChunk {
                            change_context: Some(change_context.to_string()),
                            ..UpdateFileChunk::default()
                        });
                        return Ok(());
                    }

                    if update_line == EOF_MARKER {
                        if chunks.last().is_some_and(chunk_is_blank) {
                            return Err(InvalidHunkError {
                                message: "Update hunk does not contain any lines".to_string(),
                                line_number,
                            });
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.is_end_of_file = true;
                        }
                        return Ok(());
                    }

                    if line.is_empty() {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk::default());
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.push_context_line(String::new());
                        }
                        return Ok(());
                    }

                    if let Some(line_to_add) = line.strip_prefix(' ') {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk::default());
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.push_context_line(line_to_add.to_string());
                        }
                        return Ok(());
                    }

                    if let Some(line_to_add) = line.strip_prefix('+') {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk::default());
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.new_lines.push(line_to_add.to_string());
                        }
                        return Ok(());
                    }

                    if let Some(line_to_remove) = line.strip_prefix('-') {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk::default());
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.old_lines.push(line_to_remove.to_string());
                        }
                        return Ok(());
                    }

                    if chunks.last().is_some_and(|chunk| !chunk_is_blank(chunk)) {
                        return Err(expected_context_marker(line, line_number));
                    }
                }
                Err(unexpected_update_line(line, line_number))
            }
            Mode::EndedPatch => {
                if trimmed.is_empty() {
                    Ok(())
                } else {
                    Err(InvalidPatchError("The last line of the patch must be '*** End Patch'".to_string()))
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// seek_sequence.rs
// ---------------------------------------------------------------------------

/// Find `pattern` in `lines` at or after `start`, with decreasing strictness: exact, ignoring
/// trailing whitespace, ignoring surrounding whitespace, then with common Unicode punctuation
/// normalised to ASCII. With `eof`, searching starts at the end of the file first.
pub fn seek_sequence(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let search_start = if eof && lines.len() >= pattern.len() {
        let eof_start = lines.len() - pattern.len();
        eof_start.max(start)
    } else {
        start
    };
    let last = lines.len().saturating_sub(pattern.len());
    // Exact match first.
    for i in search_start..=last {
        if lines[i..i + pattern.len()] == *pattern {
            return Some(i);
        }
    }
    // Then rstrip match.
    for i in search_start..=last {
        if pattern.iter().enumerate().all(|(p, pat)| lines[i + p].trim_end() == pat.trim_end()) {
            return Some(i);
        }
    }
    // Trim both sides.
    for i in search_start..=last {
        if pattern.iter().enumerate().all(|(p, pat)| lines[i + p].trim() == pat.trim()) {
            return Some(i);
        }
    }

    fn normalise(s: &str) -> String {
        s.trim()
            .chars()
            .map(|c| match c {
                '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
                '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
                '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
                '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}' | '\u{2007}'
                | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
                other => other,
            })
            .collect::<String>()
    }

    for i in search_start..=last {
        if pattern.iter().enumerate().all(|(p, pat)| normalise(&lines[i + p]) == normalise(pat)) {
            return Some(i);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// text_file.rs
// ---------------------------------------------------------------------------

type Replacement = (usize, usize, Vec<String>);

#[derive(Clone, Copy, Debug)]
enum LineEnding {
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

struct SourceLine {
    text: String,
    ending: Option<LineEnding>,
}

struct SourceFile {
    lines: Vec<SourceLine>,
    preferred_ending: LineEnding,
}

impl SourceFile {
    /// Split into logical lines keeping each line's ending; the first ending seen becomes the
    /// style for inserted lines (LF if none).
    fn parse(contents: &str) -> Self {
        let bytes = contents.as_bytes();
        let mut lines = Vec::new();
        let mut preferred_ending = None;
        let mut line_start = 0;
        let mut cursor = 0;
        while cursor < bytes.len() {
            let (ending, ending_len) = match bytes[cursor] {
                b'\r' if bytes.get(cursor + 1) == Some(&b'\n') => (LineEnding::CrLf, 2),
                b'\r' => (LineEnding::Cr, 1),
                b'\n' => (LineEnding::Lf, 1),
                _ => {
                    cursor += 1;
                    continue;
                }
            };
            preferred_ending.get_or_insert(ending);
            lines.push(SourceLine { text: contents[line_start..cursor].to_string(), ending: Some(ending) });
            cursor += ending_len;
            line_start = cursor;
        }
        if line_start < contents.len() {
            lines.push(SourceLine { text: contents[line_start..].to_string(), ending: None });
        }
        Self { lines, preferred_ending: preferred_ending.unwrap_or(LineEnding::Lf) }
    }

    fn line_texts(&self) -> Vec<String> {
        self.lines.iter().map(|line| line.text.clone()).collect()
    }

    /// Unchanged lines keep their endings, inserted lines use the preferred ending, and every
    /// line ends up terminated (historical trailing-newline behaviour).
    fn apply_replacements(&mut self, replacements: &[Replacement]) {
        let mut source_lines = std::mem::take(&mut self.lines).into_iter();
        let mut new_lines = Vec::new();
        let mut source_index = 0;
        for (start_idx, old_len, new_segment) in replacements {
            debug_assert!(*start_idx >= source_index);
            for line in source_lines.by_ref().take(*start_idx - source_index) {
                new_lines.push(line);
            }
            for _ in source_lines.by_ref().take(*old_len) {}
            new_lines.extend(new_segment.iter().map(|text| SourceLine {
                text: text.clone(),
                ending: Some(self.preferred_ending),
            }));
            source_index = start_idx + old_len;
        }
        new_lines.extend(source_lines);
        self.lines = new_lines;
        for line in &mut self.lines {
            line.ending.get_or_insert(self.preferred_ending);
        }
    }

    fn into_contents(self) -> String {
        let mut contents = String::new();
        for line in self.lines {
            contents.push_str(&line.text);
            if let Some(ending) = line.ending {
                contents.push_str(ending.as_str());
            }
        }
        contents
    }
}

// ---------------------------------------------------------------------------
// file_update.rs
// ---------------------------------------------------------------------------

/// Apply `chunks` to `original_contents`. `path` is only used in error messages.
pub fn apply_chunks_to_text(original_contents: &str, path: &str, chunks: &[UpdateFileChunk]) -> Result<String, String> {
    let mut source_file = SourceFile::parse(original_contents);
    let original_lines = source_file.line_texts();
    let replacements = compute_replacements(&original_lines, path, chunks)?;
    source_file.apply_replacements(&replacements);
    Ok(source_file.into_contents())
}

fn compute_replacements(original_lines: &[String], path: &str, chunks: &[UpdateFileChunk]) -> Result<Vec<Replacement>, String> {
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut line_index: usize = 0;

    for chunk in chunks {
        if let Some(ctx_line) = &chunk.change_context {
            if let Some(idx) = seek_sequence(original_lines, std::slice::from_ref(ctx_line), line_index, false) {
                line_index = idx + 1;
            } else {
                return Err(format!("Failed to find context '{ctx_line}' in {path}"));
            }
        }

        if chunk.old_lines.is_empty() {
            replacements.push((original_lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }

        let mut pattern: &[String] = &chunk.old_lines;
        let mut found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        let mut new_slice: &[String] = &chunk.new_lines;

        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            // Retry without the trailing empty line that represents the final newline.
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        }

        if let Some(start_idx) = found {
            // Keep parsed context lines in place so their contents and terminators survive.
            let mut old_start = 0;
            let mut new_start = 0;
            for &(old_context, new_context) in &chunk.context_line_indices {
                if old_context >= pattern.len() || new_context >= new_slice.len() {
                    break;
                }
                if old_start != old_context || new_start != new_context {
                    replacements.push((
                        start_idx + old_start,
                        old_context - old_start,
                        new_slice[new_start..new_context].to_vec(),
                    ));
                }
                old_start = old_context + 1;
                new_start = new_context + 1;
            }
            if old_start != pattern.len() || new_start != new_slice.len() {
                replacements.push((start_idx + old_start, pattern.len() - old_start, new_slice[new_start..].to_vec()));
            }
            line_index = start_idx + pattern.len();
        } else {
            return Err(format!("Failed to find expected lines in {}:\n{}", path, chunk.old_lines.join("\n")));
        }
    }

    replacements.sort_by_key(|(index, _, _)| *index);
    Ok(replacements)
}

// ---------------------------------------------------------------------------
// Filesystem helpers (stand-ins for exec-server's LocalFileSystem)
// ---------------------------------------------------------------------------

const MAX_READ_FILE_BYTES: u64 = 512 * 1024 * 1024;

fn absolute_cwd(cwd: &Path) -> PathBuf {
    if cwd.is_absolute() {
        normalize_lexically(cwd)
    } else {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        normalize_lexically(&base.join(cwd))
    }
}

/// Lexical normalisation as `PathUri::join` does: drop empty and `.` components, `..` pops
/// (never above the root).
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth -= 1;
                }
            }
            Component::Normal(name) => {
                out.push(name);
                depth += 1;
            }
        }
    }
    out
}

/// `Hunk::resolve_path` / `PathUri::join`.
fn resolve_path(cwd: &Path, path: &Path) -> Result<PathBuf, String> {
    let text = path.to_string_lossy();
    if text.contains('\0') {
        return Err(format!("'{text}' is invalid on '{}'", std::env::consts::OS));
    }
    if text.is_empty() {
        return Ok(cwd.to_path_buf());
    }
    Ok(normalize_lexically(&cwd.join(path)))
}

/// `regular_file::open_sync` + `local_file_system_read::read_file` + `read_file_text`.
fn read_file_text(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK so opening a FIFO does not hang (upstream uses libc::O_NONBLOCK).
        #[cfg(any(target_os = "linux", target_os = "android"))]
        options.custom_flags(0o4000);
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
        options.custom_flags(0x0004);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path `{}` is not a file", path.display()),
        ));
    }
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("file is too large to read: limit is {MAX_READ_FILE_BYTES} bytes"),
        )
    };
    if metadata.len() > MAX_READ_FILE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_READ_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_READ_FILE_BYTES {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// `file_update.rs::derive_new_contents_from_chunks`; error text is `ApplyPatchError`'s Display.
fn derive_new_contents_from_chunks(path: &Path, chunks: &[UpdateFileChunk]) -> Result<(String, String), String> {
    let original = read_file_text(path)
        .map_err(|err| format!("Failed to read file to update {}: {err}", path.display()))?;
    let new_contents = apply_chunks_to_text(&original, &path.display().to_string(), chunks)?;
    Ok((original, new_contents))
}

// ---------------------------------------------------------------------------
// Verification (invocation.rs::verify_apply_patch_args)
// ---------------------------------------------------------------------------

/// Dry-run every hunk against the current filesystem. The error string is the Display of
/// upstream's `ApplyPatchError` (the handler prefixes `apply_patch verification failed: `).
pub fn verify_patch(args: &ApplyPatchArgs, cwd: &Path) -> Result<(), String> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for hunk in &args.hunks {
        let path = resolve_path(cwd, hunk.source_path())?;
        if seen.contains(&path) {
            return Err(InvalidPatchError(format!("multiple operations target {}", path.display())).to_string());
        }
        match hunk {
            Hunk::AddFile { .. } => {}
            Hunk::DeleteFile { .. } => {
                read_file_text(&path).map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
            }
            Hunk::UpdateFile { move_path, chunks, .. } => {
                derive_new_contents_from_chunks(&path, chunks)?;
                if let Some(dest) = move_path {
                    resolve_path(cwd, dest)?;
                }
            }
        }
        seen.push(path);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Application (lib.rs::apply_hunks_to_files)
// ---------------------------------------------------------------------------

/// Paths as spelled in the patch, for the summary.
pub struct AffectedPaths {
    pub added: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

/// `print_summary`.
fn print_summary(affected: &AffectedPaths, out: &mut String) {
    out.push_str("Success. Updated the following files:\n");
    for path in &affected.added {
        out.push_str(&format!("A {}\n", path.display()));
    }
    for path in &affected.modified {
        out.push_str(&format!("M {}\n", path.display()));
    }
    for path in &affected.deleted {
        out.push_str(&format!("D {}\n", path.display()));
    }
}

/// `ensure_not_directory` (metadata follows symlinks).
fn ensure_not_directory(path: &Path) -> io::Result<()> {
    if fs::metadata(path)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path is a directory"));
    }
    Ok(())
}

/// `LocalFileSystem::remove` with `recursive: false, force: false`.
fn remove_path(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_dir() {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

/// `write_file_with_missing_parent_retry`. Upstream wraps errors with anyhow context and prints
/// them with `{}`, which shows only the outermost context, so the io cause is not shown.
fn write_file_with_missing_parent_retry(path: &Path, contents: &[u8]) -> Result<(), String> {
    match fs::write(path, contents) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|_| format!("Failed to create parent directories for {}", path.display()))?;
            }
            fs::write(path, contents).map_err(|_| format!("Failed to write file {}", path.display()))
        }
        Err(_) => Err(format!("Failed to write file {}", path.display())),
    }
}

/// Apply hunks in order; stops at the first failure (earlier hunks stay applied).
/// The error string is what upstream writes to stderr (without the trailing newline).
pub fn apply_hunks_to_files(hunks: &[Hunk], cwd: &Path) -> Result<AffectedPaths, String> {
    if hunks.is_empty() {
        return Err("No files were modified.".to_string());
    }
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deleted = Vec::new();
    for hunk in hunks {
        let affected_path = hunk.path().to_path_buf();
        let path = resolve_path(cwd, hunk.source_path())?;
        match hunk {
            Hunk::AddFile { contents, .. } => {
                write_file_with_missing_parent_retry(&path, contents.as_bytes())?;
                added.push(affected_path);
            }
            Hunk::DeleteFile { .. } => {
                let context = || format!("Failed to delete file {}", path.display());
                ensure_not_directory(&path).map_err(|_| context())?;
                remove_path(&path).map_err(|_| context())?;
                deleted.push(affected_path);
            }
            Hunk::UpdateFile { move_path, chunks, .. } => {
                let (_original, new_contents) = derive_new_contents_from_chunks(&path, chunks)?;
                if let Some(dest) = move_path {
                    let dest = resolve_path(cwd, dest)?;
                    write_file_with_missing_parent_retry(&dest, new_contents.as_bytes())?;
                    let context = || format!("Failed to remove original {}", path.display());
                    ensure_not_directory(&path).map_err(|_| context())?;
                    remove_path(&path).map_err(|_| context())?;
                } else {
                    fs::write(&path, new_contents.as_bytes())
                        .map_err(|_| format!("Failed to write file {}", path.display()))?;
                }
                modified.push(affected_path);
            }
        }
    }
    Ok(AffectedPaths { added, modified, deleted })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("mh_apply_patch_{}_{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(self.0.join("locked"), fs::Permissions::from_mode(0o755));
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wrap_patch(body: &str) -> String {
        format!("*** Begin Patch\n{body}\n*** End Patch")
    }

    fn strict(patch: &str) -> Result<Vec<Hunk>, ParseError> {
        parse_patch_text(patch, true).map(|a| a.hunks)
    }

    fn parse(patch: &str) -> Result<Vec<Hunk>, ParseError> {
        parse_patch(patch).map(|a| a.hunks)
    }

    fn hunk_err(message: &str, line_number: usize) -> ParseError {
        InvalidHunkError { message: message.to_string(), line_number }
    }

    /// Model output with the wall time forced to 0 (timing is the only nondeterminism).
    fn run0(input: &str, cwd: &Path) -> (String, bool) {
        let (text, ok) = run(input, cwd);
        let text = match text.find("\nWall time: ") {
            Some(start) => {
                let end = start + text[start + 1..].find('\n').unwrap() + 1;
                format!("{}\nWall time: 0 seconds{}", &text[..start], &text[end..])
            }
            None => text,
        };
        (text, ok)
    }

    // ----- output format -------------------------------------------------

    #[test]
    fn wall_time_formatting_matches_f32_display() {
        let f = |ms: u64| format_exec_output_for_model(0, Duration::from_millis(ms), "x");
        assert_eq!(f(0), "Exit code: 0\nWall time: 0 seconds\nOutput:\nx");
        assert_eq!(f(49), "Exit code: 0\nWall time: 0 seconds\nOutput:\nx");
        assert_eq!(f(51), "Exit code: 0\nWall time: 0.1 seconds\nOutput:\nx");
        assert_eq!(f(1234), "Exit code: 0\nWall time: 1.2 seconds\nOutput:\nx");
        assert_eq!(f(3000), "Exit code: 0\nWall time: 3 seconds\nOutput:\nx");
        assert_eq!(
            format_exec_output_for_model(1, Duration::ZERO, "boom\n"),
            "Exit code: 1\nWall time: 0 seconds\nOutput:\nboom\n"
        );
    }

    #[test]
    fn run_success_output_matches_codex() {
        let dir = TempDir::new();
        let (out, ok) = run0("*** Begin Patch\n*** Add File: hello.txt\n+hello\n*** End Patch", dir.path());
        assert!(ok);
        assert_eq!(out, "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nA hello.txt\n");
        assert_eq!(fs::read_to_string(dir.path().join("hello.txt")).unwrap(), "hello\n");

        let (out, ok) = run0("*** Begin Patch\n*** Update File: hello.txt\n@@\n-hello\n+world\n*** End Patch", dir.path());
        assert!(ok);
        assert_eq!(out, "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nM hello.txt\n");
        // Real (unforced) run on a tiny patch reports 0 seconds.
        let (out, _) = run("*** Begin Patch\n*** Delete File: hello.txt\n*** End Patch", dir.path());
        assert_eq!(out, "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nD hello.txt\n");
    }

    #[test]
    fn run_summary_order_and_path_spelling() {
        let dir = TempDir::new();
        let abs_update = dir.path().join("absolute-update.txt");
        fs::write(dir.path().join("relative-delete.txt"), "d\n").unwrap();
        fs::write(dir.path().join("relative-update.txt"), "relative old\n").unwrap();
        fs::write(&abs_update, "absolute old\n").unwrap();
        fs::write(dir.path().join("src.txt"), "line\n").unwrap();
        let patch = wrap_patch(&format!(
            "*** Delete File: relative-delete.txt\n*** Update File: relative-update.txt\n@@\n-relative old\n+relative new\n*** Add File: ./sub/../relative-add.txt\n+x\n*** Update File: {}\n@@\n-absolute old\n+absolute new\n*** Update File: src.txt\n*** Move to: moved/dst.txt\n@@\n-line\n+line2",
            abs_update.display()
        ));
        let (out, ok) = run0(&patch, dir.path());
        assert!(ok, "{out}");
        assert_eq!(
            out,
            format!(
                "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nA ./sub/../relative-add.txt\nM relative-update.txt\nM {}\nM moved/dst.txt\nD relative-delete.txt\n",
                abs_update.display()
            )
        );
        assert_eq!(fs::read_to_string(dir.path().join("relative-add.txt")).unwrap(), "x\n");
        assert_eq!(fs::read_to_string(dir.path().join("moved/dst.txt")).unwrap(), "line2\n");
        assert!(!dir.path().join("src.txt").exists());
        assert!(!dir.path().join("relative-delete.txt").exists());
        assert_eq!(fs::read_to_string(&abs_update).unwrap(), "absolute new\n");
    }

    #[test]
    fn run_parse_errors_have_no_exit_code_header() {
        let dir = TempDir::new();
        assert_eq!(
            run("bad", dir.path()),
            ("apply_patch verification failed: invalid patch: The first line of the patch must be '*** Begin Patch'".to_string(), false)
        );
        assert_eq!(
            run("*** Begin Patch\n*** Add File: a\n+a", dir.path()),
            ("apply_patch verification failed: invalid patch: The last line of the patch must be '*** End Patch'".to_string(), false)
        );
        assert_eq!(
            run("*** Begin Patch\n*** Frobnicate File: foo\n*** End Patch", dir.path()),
            ("apply_patch verification failed: invalid hunk at line 2, '*** Frobnicate File: foo' is not a valid hunk header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'".to_string(), false)
        );
        assert_eq!(
            run("*** Begin Patch\n*** Update File: foo.txt\n*** End Patch", dir.path()),
            ("apply_patch verification failed: invalid hunk at line 2, Update file hunk for path 'foo.txt' is empty".to_string(), false)
        );
    }

    #[test]
    fn run_verification_errors() {
        let dir = TempDir::new();
        let d = dir.path().display();
        fs::write(dir.path().join("modify.txt"), "line1\nline2\n").unwrap();
        assert_eq!(
            run(&wrap_patch("*** Update File: modify.txt\n@@\n-missing\n+changed"), dir.path()),
            (format!("apply_patch verification failed: Failed to find expected lines in {d}/modify.txt:\nmissing"), false)
        );
        assert_eq!(
            run(&wrap_patch("*** Update File: modify.txt\n@@ fn nope()\n-line1\n+x"), dir.path()),
            (format!("apply_patch verification failed: Failed to find context 'fn nope()' in {d}/modify.txt"), false)
        );
        assert_eq!(
            run(&wrap_patch("*** Update File: missing.txt\n@@\n-old\n+new"), dir.path()),
            (format!("apply_patch verification failed: Failed to read file to update {d}/missing.txt: No such file or directory (os error 2)"), false)
        );
        assert_eq!(
            run(&wrap_patch("*** Delete File: missing.txt"), dir.path()),
            (format!("apply_patch verification failed: Failed to read {d}/missing.txt: No such file or directory (os error 2)"), false)
        );
        fs::create_dir(dir.path().join("dir")).unwrap();
        assert_eq!(
            run(&wrap_patch("*** Delete File: dir"), dir.path()),
            (format!("apply_patch verification failed: Failed to read {d}/dir: path `{d}/dir` is not a file"), false)
        );
        fs::write(dir.path().join("bin.dat"), [0xff, 0xfe]).unwrap();
        assert_eq!(
            run(&wrap_patch("*** Delete File: bin.dat"), dir.path()),
            (format!("apply_patch verification failed: Failed to read {d}/bin.dat: invalid utf-8 sequence of 1 bytes from index 0"), false)
        );
        assert_eq!(
            run(&wrap_patch("*** Add File: a.txt\n+x\n*** Delete File: ./a.txt"), dir.path()),
            (format!("apply_patch verification failed: invalid patch: multiple operations target {d}/a.txt"), false)
        );
        // Verification failed => nothing was written (unlike the standalone CLI, scenario 015).
        assert_eq!(
            run(&wrap_patch("*** Add File: created.txt\n+hello\n*** Update File: missing.txt\n@@\n-old\n+new"), dir.path()).1,
            false
        );
        assert!(!dir.path().join("created.txt").exists());
        assert!(!dir.path().join("a.txt").exists());
    }

    #[test]
    fn run_empty_patch_is_rejected() {
        let dir = TempDir::new();
        assert_eq!(run("*** Begin Patch\n*** End Patch", dir.path()), ("patch rejected: empty patch".to_string(), false));
        // The library/CLI path reports it differently.
        assert_eq!(
            apply("*** Begin Patch\n*** End Patch", dir.path()),
            (String::new(), "No files were modified.\n".to_string(), false)
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_exec_failure_has_exit_code_1_header() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("f.txt"), "old\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(locked.join("probe"), "x").is_ok() {
            return; // running as root; permissions are not enforced
        }
        let (out, ok) = run0(&wrap_patch("*** Add File: locked/new.txt\n+after"), dir.path());
        assert!(!ok);
        assert_eq!(out, format!("Exit code: 1\nWall time: 0 seconds\nOutput:\nFailed to write file {}/locked/new.txt\n", dir.path().display()));
        let (out, ok) = run0(&wrap_patch("*** Delete File: locked/f.txt"), dir.path());
        assert!(!ok);
        assert_eq!(out, format!("Exit code: 1\nWall time: 0 seconds\nOutput:\nFailed to delete file {}/locked/f.txt\n", dir.path().display()));
        let (out, ok) = run0(&wrap_patch("*** Update File: locked/f.txt\n*** Move to: out/f.txt\n@@\n-old\n+new"), dir.path());
        assert!(!ok);
        assert_eq!(out, format!("Exit code: 1\nWall time: 0 seconds\nOutput:\nFailed to remove original {}/locked/f.txt\n", dir.path().display()));
        // The destination write before the failing removal stays committed.
        assert_eq!(fs::read_to_string(dir.path().join("out/f.txt")).unwrap(), "new\n");
    }

    // ----- apply (library / CLI semantics, tests/suite/tool.rs) ----------

    fn assert_updates(file: &str, original: &[u8], patch: &str, expected: &[u8]) {
        let dir = TempDir::new();
        fs::write(dir.path().join(file), original).unwrap();
        let (stdout, stderr, ok) = apply(patch, dir.path());
        assert!(ok, "{stderr}");
        assert_eq!(stdout, format!("Success. Updated the following files:\nM {file}\n"));
        assert_eq!(stderr, "");
        assert_eq!(fs::read(dir.path().join(file)).unwrap(), expected);
    }

    #[test]
    fn add_update_delete_move() {
        let dir = TempDir::new();
        fs::write(dir.path().join("modify.txt"), "line1\nline2\n").unwrap();
        fs::write(dir.path().join("delete.txt"), "obsolete\n").unwrap();
        let patch = "*** Begin Patch\n*** Add File: nested/new.txt\n+created\n*** Delete File: delete.txt\n*** Update File: modify.txt\n@@\n-line2\n+changed\n*** End Patch";
        let (stdout, stderr, ok) = apply(patch, dir.path());
        assert!(ok);
        assert_eq!(stdout, "Success. Updated the following files:\nA nested/new.txt\nM modify.txt\nD delete.txt\n");
        assert_eq!(stderr, "");
        assert_eq!(fs::read_to_string(dir.path().join("nested/new.txt")).unwrap(), "created\n");
        assert_eq!(fs::read_to_string(dir.path().join("modify.txt")).unwrap(), "line1\nchanged\n");
        assert!(!dir.path().join("delete.txt").exists());

        fs::create_dir_all(dir.path().join("old")).unwrap();
        fs::write(dir.path().join("old/name.txt"), "old content\n").unwrap();
        let (stdout, _, ok) = apply(
            "*** Begin Patch\n*** Update File: old/name.txt\n*** Move to: renamed/dir/name.txt\n@@\n-old content\n+new content\n*** End Patch",
            dir.path(),
        );
        assert!(ok);
        assert_eq!(stdout, "Success. Updated the following files:\nM renamed/dir/name.txt\n");
        assert!(!dir.path().join("old/name.txt").exists());
        assert_eq!(fs::read_to_string(dir.path().join("renamed/dir/name.txt")).unwrap(), "new content\n");
    }

    #[test]
    fn add_and_move_overwrite_existing() {
        let dir = TempDir::new();
        fs::write(dir.path().join("duplicate.txt"), "old content\n").unwrap();
        let (stdout, _, ok) = apply("*** Begin Patch\n*** Add File: duplicate.txt\n+new content\n*** End Patch", dir.path());
        assert!(ok);
        assert_eq!(stdout, "Success. Updated the following files:\nA duplicate.txt\n");
        assert_eq!(fs::read_to_string(dir.path().join("duplicate.txt")).unwrap(), "new content\n");
        fs::write(dir.path().join("from.txt"), "from\n").unwrap();
        let (_, _, ok) = apply("*** Begin Patch\n*** Update File: from.txt\n*** Move to: duplicate.txt\n@@\n-from\n+new\n*** End Patch", dir.path());
        assert!(ok);
        assert_eq!(fs::read_to_string(dir.path().join("duplicate.txt")).unwrap(), "new\n");
        assert!(!dir.path().join("from.txt").exists());
    }

    #[test]
    fn multiple_chunks_and_interleaved_changes() {
        assert_updates(
            "multi.txt",
            b"foo\nbar\nbaz\nqux\n",
            &wrap_patch("*** Update File: multi.txt\n@@\n foo\n-bar\n+BAR\n@@\n baz\n-qux\n+QUX"),
            b"foo\nBAR\nbaz\nQUX\n",
        );
        assert_updates(
            "interleaved.txt",
            b"a\nb\nc\nd\ne\nf\n",
            &wrap_patch("*** Update File: interleaved.txt\n@@\n a\n-b\n+B\n@@\n c\n d\n-e\n+E\n@@\n f\n+g\n*** End of File"),
            b"a\nB\nc\nd\nE\nf\ng\n",
        );
        assert_updates(
            "multi2.txt",
            b"line1\nline2\nline3\nline4\n",
            &wrap_patch("*** Update File: multi2.txt\n@@\n-line2\n+changed2\n@@\n-line4\n+changed4"),
            b"line1\nchanged2\nline3\nchanged4\n",
        );
        // Pure addition chunk appends at EOF, sorted after later replacements.
        assert_updates(
            "panic.txt",
            b"line1\nline2\nline3\n",
            &wrap_patch("*** Update File: panic.txt\n@@\n+after-context\n+second-line\n@@\n line1\n-line2\n-line3\n+line2-replacement"),
            b"line1\nline2-replacement\nafter-context\nsecond-line\n",
        );
    }

    #[test]
    fn change_context_header_narrows_search() {
        assert_updates(
            "ctx.py",
            b"def a():\n    pass\ndef b():\n    pass\n",
            &wrap_patch("*** Update File: ctx.py\n@@ def b():\n-    pass\n+    return 1"),
            b"def a():\n    pass\ndef b():\n    return 1\n",
        );
    }

    #[test]
    fn end_of_file_marker() {
        assert_updates("insert.txt", b"foo\nbar\nbaz\n", &wrap_patch("*** Update File: insert.txt\n@@\n+quux\n*** End of File"), b"foo\nbar\nbaz\nquux\n");
        // With *** End of File the match is anchored at the end even if it also occurs earlier.
        assert_updates("eof.txt", b"x\ny\nx\n", &wrap_patch("*** Update File: eof.txt\n@@\n-x\n+z\n*** End of File"), b"x\ny\nz\n");
        // Overlapping EOF chunk fails (tool.rs test_apply_patch_cli_rejects_overlapping_end_of_file_chunks).
        let dir = TempDir::new();
        fs::write(dir.path().join("overlapping.txt"), "one\n").unwrap();
        let (stdout, stderr, ok) = apply(
            "*** Begin Patch\n*** Update File: overlapping.txt\n@@\n-one\n+first\n@@\n-one\n+second\n*** End of File\n*** End Patch",
            dir.path(),
        );
        assert!(!ok);
        assert_eq!(stdout, "");
        assert_eq!(stderr, format!("Failed to find expected lines in {}/overlapping.txt:\none\n", dir.path().display()));
        assert_eq!(fs::read_to_string(dir.path().join("overlapping.txt")).unwrap(), "one\n");
    }

    #[test]
    fn fuzzy_matching_levels() {
        // trailing whitespace
        assert_updates("ws.txt", b"foo   \nbar\t\n", &wrap_patch("*** Update File: ws.txt\n@@\n-foo\n+FOO\n bar"), b"FOO\nbar\t\n");
        // leading + trailing whitespace
        assert_updates("ws2.txt", b"    foo   \n", &wrap_patch("*** Update File: ws2.txt\n@@\n-foo\n+bar"), b"bar\n");
        // unicode punctuation (lib.rs test_update_line_with_unicode_dash)
        assert_updates(
            "unicode.py",
            "import asyncio  # local import \u{2013} avoids top\u{2011}level dep\n".as_bytes(),
            &wrap_patch("*** Update File: unicode.py\n@@\n-import asyncio  # local import - avoids top-level dep\n+import asyncio  # HELLO"),
            b"import asyncio  # HELLO\n",
        );
        assert_updates(
            "quotes.txt",
            "say \u{201C}hi\u{201D}\u{00A0}it\u{2019}s\n".as_bytes(),
            &wrap_patch("*** Update File: quotes.txt\n@@\n-say \"hi\" it's\n+ok"),
            b"ok\n",
        );
    }

    #[test]
    fn seek_sequence_cases() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(seek_sequence(&v(&["foo", "bar", "baz"]), &v(&["bar", "baz"]), 0, false), Some(1));
        assert_eq!(seek_sequence(&v(&["foo   ", "bar\t\t"]), &v(&["foo", "bar"]), 0, false), Some(0));
        assert_eq!(seek_sequence(&v(&["    foo   ", "   bar\t"]), &v(&["foo", "bar"]), 0, false), Some(0));
        assert_eq!(seek_sequence(&v(&["just one line"]), &v(&["too", "many", "lines"]), 0, false), None);
        assert_eq!(seek_sequence(&v(&["a"]), &v(&[]), 0, false), Some(0));
        assert_eq!(seek_sequence(&v(&["a", "b", "a"]), &v(&["a"]), 0, true), Some(2));
        assert_eq!(seek_sequence(&v(&["a\u{2014}b"]), &v(&["a-b"]), 0, false), Some(0));
    }

    #[test]
    fn line_endings_preserved() {
        let p = "*** Begin Patch\n*** Update File: crlf.txt\n@@\n-one\n+uno\n@@\n two\n+\n+between\n three\n*** End Patch";
        assert_updates("crlf.txt", b"one\r\ntwo\r\nthree\r\n", p, b"uno\r\ntwo\r\n\r\nbetween\r\nthree\r\n");
        let p = "*** Begin Patch\n*** Update File: cr.txt\n@@\n-one\n+uno\n@@\n two\n+\n+between\n three\n*** End Patch";
        assert_updates("cr.txt", b"one\rtwo\rthree\r", p, b"uno\rtwo\r\rbetween\rthree\r");
        assert_updates("trailing_blank.txt", b"a\r\n\r\n", "*** Begin Patch\n*** Update File: trailing_blank.txt\n@@\n+new\n*** End Patch", b"a\r\n\r\nnew\r\n");
        assert_updates("repeated.txt", b"a\nb\n", "*** Begin Patch\n*** Update File: repeated.txt\n@@\n-a\n-b\n+b\n+b\n+a\n*** End Patch", b"b\nb\na\n");
        assert_updates("repeated_context.txt", b"same\r\nsame\n", "*** Begin Patch\n*** Update File: repeated_context.txt\n@@\n-same\n same\n*** End Patch", b"same\n");
        assert_updates(
            "mixed.txt",
            b"one\r\ntwo\rthree\nfour\r\n",
            "*** Begin Patch\n*** Update File: mixed.txt\n@@\n one\n two\n-three\n+THREE\n four\n*** End Patch",
            b"one\r\ntwo\rTHREE\r\nfour\r\n",
        );
        assert_updates("no_trailing_newline.txt", b"one\r\ntwo", "*** Begin Patch\n*** Update File: no_trailing_newline.txt\n@@\n-one\n+ONE\n*** End Patch", b"ONE\r\ntwo\r\n");
        assert_updates(
            "no_newline.txt",
            b"no newline at end",
            "*** Begin Patch\n*** Update File: no_newline.txt\n@@\n-no newline at end\n+first line\n+second line\n*** End Patch",
            b"first line\nsecond line\n",
        );
        // CRLF in the patch text itself.
        assert_updates("p.txt", b"old\n", "*** Begin Patch\r\n*** Update File: p.txt\r\n@@\r\n-old\r\n+new\r\n*** End Patch\r\n", b"new\n");
    }

    #[test]
    fn apply_cli_error_texts() {
        let dir = TempDir::new();
        let d = dir.path().display();
        assert_eq!(
            apply("*** Begin Patch\n*** Update File: foo.txt\n*** End Patch", dir.path()),
            (String::new(), "Invalid patch hunk on line 2: Update file hunk for path 'foo.txt' is empty\n".to_string(), false)
        );
        assert_eq!(apply("nope", dir.path()).1, "Invalid patch: The first line of the patch must be '*** Begin Patch'\n");
        assert_eq!(apply(&wrap_patch("*** Delete File: missing.txt"), dir.path()).1, format!("Failed to delete file {d}/missing.txt\n"));
        fs::create_dir(dir.path().join("dir")).unwrap();
        assert_eq!(apply(&wrap_patch("*** Delete File: dir"), dir.path()).1, format!("Failed to delete file {d}/dir\n"));
        assert_eq!(
            apply(&wrap_patch("*** Update File: missing.txt\n@@\n-old\n+new"), dir.path()).1,
            format!("Failed to read file to update {d}/missing.txt: No such file or directory (os error 2)\n")
        );
        // Partial success is left in place by the CLI path.
        let (stdout, stderr, ok) = apply(&wrap_patch("*** Add File: created.txt\n+hello\n*** Update File: missing.txt\n@@\n-old\n+new"), dir.path());
        assert!(!ok);
        assert_eq!(stdout, "");
        assert_eq!(stderr, format!("Failed to read file to update {d}/missing.txt: No such file or directory (os error 2)\n"));
        assert_eq!(fs::read_to_string(dir.path().join("created.txt")).unwrap(), "hello\n");
    }

    // ----- parser (parser.rs / streaming_parser.rs tests) ----------------

    #[test]
    fn parse_basic() {
        assert_eq!(strict("bad"), Err(InvalidPatchError("The first line of the patch must be '*** Begin Patch'".into())));
        assert_eq!(strict("*** Begin Patch\nbad"), Err(InvalidPatchError("The last line of the patch must be '*** End Patch'".into())));
        assert_eq!(
            strict(concat!("*** Begin Patch", " ", "\n*** Add File: foo\n+hi\n", " ", "*** End Patch")),
            Ok(vec![Hunk::AddFile { path: PathBuf::from("foo"), contents: "hi\n".into() }])
        );
        assert_eq!(strict("*** Begin Patch\n*** Update File: test.py\n*** End Patch"), Err(hunk_err("Update file hunk for path 'test.py' is empty", 2)));
        assert_eq!(strict("*** Begin Patch\n*** End Patch"), Ok(vec![]));
        assert_eq!(
            strict("*** Begin Patch\n*** Add File: path/add.py\n+abc\n+def\n*** Delete File: path/delete.py\n*** Update File: path/update.py\n*** Move to: path/update2.py\n@@ def f():\n-    pass\n+    return 123\n*** End Patch"),
            Ok(vec![
                Hunk::AddFile { path: "path/add.py".into(), contents: "abc\ndef\n".into() },
                Hunk::DeleteFile { path: "path/delete.py".into() },
                Hunk::UpdateFile {
                    path: "path/update.py".into(),
                    move_path: Some("path/update2.py".into()),
                    chunks: vec![UpdateFileChunk {
                        change_context: Some("def f():".into()),
                        old_lines: vec!["    pass".into()],
                        new_lines: vec!["    return 123".into()],
                        context_line_indices: vec![],
                        is_end_of_file: false,
                    }],
                },
            ])
        );
        assert_eq!(
            strict("*** Begin Patch\n*** Update File: file2.py\n import foo\n+bar\n*** End Patch"),
            Ok(vec![Hunk::UpdateFile {
                path: "file2.py".into(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["import foo".into()],
                    new_lines: vec!["import foo".into(), "bar".into()],
                    context_line_indices: vec![(0, 0)],
                    is_end_of_file: false,
                }],
            }])
        );
    }

    #[test]
    fn parse_end_of_file_and_blank_lines() {
        let args = parse_patch("*** Begin Patch\n*** Update File: file.txt\n@@\n+quux\n*** End of File\n\n*** End Patch").unwrap();
        assert_eq!(
            args.hunks,
            vec![Hunk::UpdateFile {
                path: "file.txt".into(),
                move_path: None,
                chunks: vec![UpdateFileChunk { new_lines: vec!["quux".into()], is_end_of_file: true, ..Default::default() }],
            }]
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Update File: file.txt\n@@\n context before\n\n context after\n*** End Patch"),
            Ok(vec![Hunk::UpdateFile {
                path: "file.txt".into(),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["context before".into(), String::new(), "context after".into()],
                    new_lines: vec!["context before".into(), String::new(), "context after".into()],
                    context_line_indices: vec![(0, 0), (1, 1), (2, 2)],
                    is_end_of_file: false,
                }],
            }])
        );
        // Indented update marker is a context line.
        let hunks = parse("*** Begin Patch\n*** Update File: a.txt\n@@\n-old a\n+new a\n *** Update File: b.txt\n@@\n-old b\n+new b\n*** End Patch").unwrap();
        assert_eq!(hunks.len(), 1);
        if let Hunk::UpdateFile { chunks, .. } = &hunks[0] {
            assert_eq!(chunks.len(), 2);
            assert_eq!(chunks[0].old_lines, vec!["old a".to_string(), "*** Update File: b.txt".to_string()]);
            assert_eq!(chunks[0].context_line_indices, vec![(1, 1)]);
        } else {
            panic!()
        }
        // "\r\r\n" keeps one '\r'?  lines() strips "\r\n", the parser strips one more '\r'.
        let hunks = parse("*** Begin Patch\r\n*** Update File: file.txt\r\n@@\r\n-old\r\r\n+new\r\n*** End Patch\r\n").unwrap();
        if let Hunk::UpdateFile { chunks, .. } = &hunks[0] {
            assert_eq!(chunks[0].old_lines, vec!["old".to_string()]);
        } else {
            panic!()
        }
    }

    #[test]
    fn parse_lenient_heredoc() {
        let patch_text = "*** Begin Patch\n*** Update File: file2.py\n import foo\n+bar\n*** End Patch";
        let first_err = Err(InvalidPatchError("The first line of the patch must be '*** Begin Patch'".into()));
        for wrapped in [format!("<<EOF\n{patch_text}\nEOF\n"), format!("<<'EOF'\n{patch_text}\nEOF\n"), format!("<<\"EOF\"\n{patch_text}\nEOF\n")] {
            assert_eq!(strict(&wrapped), first_err.clone());
            let args = parse_patch(&wrapped).unwrap();
            assert_eq!(args.patch, patch_text);
            assert_eq!(args.hunks.len(), 1);
        }
        assert_eq!(parse(&format!("<<\"EOF'\n{patch_text}\nEOF\n")), first_err.clone());
        assert_eq!(
            parse("<<EOF\n*** Begin Patch\n*** Update File: file2.py\nEOF\n"),
            Err(InvalidPatchError("The last line of the patch must be '*** End Patch'".into()))
        );
        // And through run(): heredoc-wrapped freeform input applies.
        let dir = TempDir::new();
        let (out, ok) = run0("<<'EOF'\n*** Begin Patch\n*** Add File: h.txt\n+hi\n*** End Patch\nEOF\n", dir.path());
        assert!(ok);
        assert_eq!(out, "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nA h.txt\n");
    }

    #[test]
    fn parse_environment_id() {
        let args = parse_patch("*** Begin Patch\n*** Environment ID: remote\n*** Add File: hello.txt\n+hello\n*** End Patch").unwrap();
        assert_eq!(args.environment_id.as_deref(), Some("remote"));
        assert_eq!(args.hunks.len(), 1);
        assert_eq!(
            parse("*** Begin Patch\n*** Environment ID:   \n*** Add File: hello.txt\n+hello\n*** End Patch"),
            Err(InvalidPatchError("apply_patch environment_id cannot be empty".into()))
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Environment ID: first\n*** Environment ID: second\n*** End Patch"),
            Err(InvalidPatchError("apply_patch environment_id cannot be specified more than once".into()))
        );
    }

    #[test]
    fn parse_errors_streaming_suite() {
        let header = |s: &str, n| hunk_err(&format!("'{s}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"), n);
        assert_eq!(parse("*** Begin Patch\nbad\n*** End Patch"), Err(header("bad", 2)));
        assert_eq!(parse("*** Begin Patch\n*** Add File: file.txt\nbad\n*** End Patch"), Err(header("bad", 3)));
        assert_eq!(parse("*** Begin Patch\n*** Delete File: file.txt\nbad\n*** End Patch"), Err(header("bad", 3)));
        assert_eq!(
            parse("*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n*** Delete File: other.txt\n*** End Patch"),
            Err(hunk_err("Update file hunk for path 'old.txt' is empty", 2))
        );
        assert_eq!(parse("*** Begin Patch\n*** Update File: file.txt\n@@\n*** End Patch"), Err(hunk_err("Update hunk does not contain any lines", 4)));
        assert_eq!(parse("*** Begin Patch\n*** Update File: file.txt\n@@\n*** End of File\n*** End Patch"), Err(hunk_err("Update hunk does not contain any lines", 4)));
        let unexpected = |s: &str, n| hunk_err(&format!("Unexpected line found in update hunk: '{s}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"), n);
        assert_eq!(parse("*** Begin Patch\n*** Update File: file.txt\n@@\n@@\n-a\n*** End Patch"), Err(unexpected("@@", 4)));
        assert_eq!(parse("*** Begin Patch\n*** Update File: file.txt\n@@\n*** Update File: other.txt\n*** End Patch"), Err(unexpected("*** Update File: other.txt", 4)));
        assert_eq!(parse("*** Begin Patch\n*** Update File: file.txt\nbad\n*** End Patch"), Err(unexpected("bad", 3)));
        assert_eq!(
            parse("*** Begin Patch\n*** Update File: file.txt\n@@\n-old\nbad\n*** End Patch"),
            Err(hunk_err("Expected update hunk to start with a @@ context marker, got: 'bad'", 5))
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n*** End of File\n+x\n*** End Patch"),
            Err(hunk_err("Expected update hunk to start with a @@ context marker, got: '+x'", 6))
        );
        // Content after End Patch: boundary check catches it first.
        assert_eq!(
            parse("*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch\nextra\n"),
            Err(InvalidPatchError("The last line of the patch must be '*** End Patch'".into()))
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Add File: a\n+x\n*** End Patch\n*** Add File: b\n+y\n*** End Patch"),
            Err(InvalidPatchError("The last line of the patch must be '*** End Patch'".into()))
        );
    }

    // ----- upstream scenario fixtures (if the codex checkout is present) --

    #[derive(Debug, PartialEq)]
    enum Entry {
        File(Vec<u8>),
        Dir,
    }

    fn snapshot(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Entry>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                out.insert(rel, Entry::Dir);
                snapshot(root, &path, out);
            } else {
                out.insert(rel, Entry::File(fs::read(&path).unwrap()));
            }
        }
    }

    fn copy_dir(src: &Path, dst: &Path) {
        for entry in fs::read_dir(src).unwrap() {
            let path = entry.unwrap().path();
            let target = dst.join(path.file_name().unwrap());
            if path.is_dir() {
                fs::create_dir_all(&target).unwrap();
                copy_dir(&path, &target);
            } else {
                fs::copy(&path, &target).unwrap();
            }
        }
    }

    #[test]
    fn upstream_scenarios() {
        let root = std::env::var_os("CODEX_APPLY_PATCH_SCENARIOS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp/mh-p7/codex-src/codex-rs/apply-patch/tests/fixtures/scenarios"));
        if !root.is_dir() {
            eprintln!("skipping: {} not found", root.display());
            return;
        }
        let mut count = 0;
        for scenario in fs::read_dir(&root).unwrap() {
            let dir = scenario.unwrap().path();
            if !dir.is_dir() {
                continue;
            }
            let tmp = TempDir::new();
            if dir.join("input").is_dir() {
                copy_dir(&dir.join("input"), tmp.path());
            }
            let patch = fs::read_to_string(dir.join("patch.txt")).unwrap();
            let _ = apply(&patch, tmp.path());
            let mut expected = Default::default();
            if dir.join("expected").is_dir() {
                snapshot(&dir.join("expected"), &dir.join("expected"), &mut expected);
            }
            let mut actual = Default::default();
            snapshot(tmp.path(), tmp.path(), &mut actual);
            assert_eq!(actual, expected, "scenario {}", dir.display());
            count += 1;
        }
        assert!(count >= 20, "only {count} scenarios found");
    }
}
