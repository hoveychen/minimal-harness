//! Replays function calls through the harness's tools, for comparison with gemini-cli's captured
//! function responses (`scripts/gemini-golden.py`).
//!
//! `replay WORKDIR GEMINI_HOME SESSION < calls.jsonl` — each input line `{"name","args","id"}`,
//! each output line `{"output"|"error": text, "images": n}`.

use mh_core::json::Json;
use mh_harness_gemini::tools;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let ctx = tools::Ctx::new(Path::new(&a[0]), Path::new(&a[1]), &a[2]);
    let defs = tools::declarations();
    let abort = AtomicBool::new(false);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        if line.trim().is_empty() {
            continue;
        }
        let j = Json::parse(&line).expect("json line");
        let name = j.str("name").unwrap_or("");
        let args = j.get("args").map(|a| a.to_string()).unwrap_or_default();
        let id = j.str("id").unwrap_or("call");
        let r = tools::run(&ctx, &defs, name, &args, id, &abort);
        let o = Json::obj().with(if r.is_error { "error" } else { "output" }, r.text.as_str()).with("images", r.parts.len() as u64);
        writeln!(out, "{}", o.to_string()).unwrap();
        out.flush().unwrap();
    }
}
