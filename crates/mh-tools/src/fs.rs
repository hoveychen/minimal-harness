//! read / write / edit with dsh's envelopes and read-before-modify observation policy.

use crate::{Ctx, Seen};
use mh_core::json::Json;
use std::path::Path;

const MAX_LIMIT: usize = 2000;
const MAX_BYTES: usize = 51200;
const MAX_LINE: usize = 2000;

fn seen(p: &Path) -> Option<Seen> {
    let m = std::fs::metadata(p).ok()?;
    Some(Seen { mtime: m.modified().ok(), len: m.len() })
}

pub(super) fn record(ctx: &Ctx, p: &Path) {
    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if let Some(s) = seen(&real) {
        ctx.observed.lock().unwrap().insert(real, s);
    }
}

fn pos_int(args: &Json, k: &str) -> Result<Option<usize>, String> {
    match args.num(k) {
        None => Ok(None),
        Some(n) if n >= 1.0 && n.fract() == 0.0 => Ok(Some(n as usize)),
        Some(_) => Err(format!("{} must be a positive integer", k)),
    }
}

fn path_arg(args: &Json) -> Result<&str, String> {
    match args.str("file_path") {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err("file_path must be a non-empty string".into()),
    }
}

pub fn read(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let fp = path_arg(args)?;
    let offset = pos_int(args, "offset")?.unwrap_or(1);
    let limit = pos_int(args, "limit")?.unwrap_or(MAX_LIMIT);
    if limit > MAX_LIMIT {
        return Err(format!("limit must be less than or equal to {}", MAX_LIMIT));
    }
    let target = ctx.resolve(fp);
    let disp = target.to_string_lossy().to_string();
    let meta = std::fs::metadata(&target).map_err(|_| format!("cannot read \"{}\": not found", disp))?;
    if !meta.is_file() {
        return Err(format!("cannot read \"{}\": not a regular file", disp));
    }
    let bytes = std::fs::read(&target).map_err(|e| format!("cannot read \"{}\": {}", disp, e))?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!("cannot read \"{}\": binary file", disp));
    }
    let text = String::from_utf8(bytes).map_err(|_| format!("cannot read \"{}\": invalid UTF-8 text", disp))?;
    let real = std::fs::canonicalize(&target).unwrap_or(target.clone());
    record(ctx, &real);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    if text.is_empty() {
        lines.clear();
    }
    let total = lines.len();
    if offset > 1 && offset > total {
        return Err(format!("offset {} is out of range for \"{}\" ({} lines)", offset, disp, total));
    }
    let mut out_lines = Vec::new();
    let mut bytes_used = 0usize;
    let mut capped = false;
    for (i, l) in lines.iter().enumerate().skip(offset - 1).take(limit) {
        let l = l.strip_suffix('\r').unwrap_or(l);
        let shown = if l.chars().count() > MAX_LINE {
            format!("{}... (line truncated to {} chars)", l.chars().take(MAX_LINE).collect::<String>(), MAX_LINE)
        } else {
            l.to_string()
        };
        let add = shown.len() + if out_lines.is_empty() { 0 } else { 1 };
        if bytes_used + add > MAX_BYTES {
            capped = true;
            break;
        }
        bytes_used += add;
        out_lines.push(format!("{}: {}", i + 1, shown));
    }
    let end = if out_lines.is_empty() { offset.saturating_sub(1) } else { offset - 1 + out_lines.len() };
    let footer = if capped {
        format!("(Output capped. Showing lines {}-{}. Use offset={} to continue.)", offset, end, end + 1)
    } else if end < total {
        format!("(Showing lines {}-{} of {}. Use offset={} to continue.)", offset, end, total, end + 1)
    } else {
        format!("(End of file - total {} lines)", total)
    };
    let body = if out_lines.is_empty() { footer } else { format!("{}\n\n{}", out_lines.join("\n"), footer) };
    Ok(format!("<path>{}</path>\n<type>file</type>\n<content>\n{}\n</content>", real.to_string_lossy(), body))
}

/// Existing files must have been observed (read/written/edited) and unchanged since.
fn check_observed(ctx: &Ctx, target: &Path, disp: &str, verb: &str) -> Result<(), String> {
    let real = std::fs::canonicalize(target).unwrap_or(target.to_path_buf());
    let obs = ctx.observed.lock().unwrap().get(&real).cloned();
    match obs {
        None => Err(format!("cannot modify \"{}\": file has not been read — read the file, then retry", real.to_string_lossy())),
        Some(s) => {
            if seen(&real).as_ref() != Some(&s) {
                Err(format!("cannot {} \"{}\": file changed since it was read — re-read the file, then retry", verb, disp))
            } else {
                Ok(())
            }
        }
    }
}

pub fn write(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let fp = path_arg(args)?;
    let content = args.str("content").unwrap_or("");
    let target = ctx.resolve(fp);
    let disp = target.to_string_lossy().to_string();
    let exists = match std::fs::metadata(&target) {
        Ok(m) if !m.is_file() => return Err(format!("cannot write \"{}\": not a regular file", disp)),
        Ok(_) => true,
        Err(_) => false,
    };
    if exists {
        check_observed(ctx, &target, &disp, "write")?;
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot write \"{}\": {}", disp, e))?;
    }
    std::fs::write(&target, content).map_err(|e| format!("cannot write \"{}\": {}", disp, e))?;
    record(ctx, &target);
    let real = std::fs::canonicalize(&target).unwrap_or(target);
    Ok(format!("<path>{}</path>\n<type>file</type>\n<content>\n{} file\n</content>", real.to_string_lossy(), if exists { "Updated" } else { "Created" }))
}

pub fn edit(ctx: &Ctx, args: &Json) -> Result<String, String> {
    let fp = path_arg(args)?;
    let old = args.str("old_string").unwrap_or("");
    let new = args.str("new_string").unwrap_or("");
    let all = args.get("replace_all").and_then(|v| v.as_bool()).unwrap_or(false);
    if old.is_empty() {
        return Err("old_string must be a non-empty string".into());
    }
    if old == new {
        return Err("old_string and new_string must differ".into());
    }
    let target = ctx.resolve(fp);
    let disp = target.to_string_lossy().to_string();
    match std::fs::metadata(&target) {
        Err(_) => return Err(format!("cannot edit \"{}\": not found", disp)),
        Ok(m) if !m.is_file() => return Err(format!("cannot edit \"{}\": not a regular file", disp)),
        _ => {}
    }
    check_observed(ctx, &target, &disp, "edit")?;
    let bytes = std::fs::read(&target).map_err(|e| format!("cannot edit \"{}\": {}", disp, e))?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!("cannot edit \"{}\": binary file", disp));
    }
    let text = String::from_utf8(bytes).map_err(|_| format!("cannot edit \"{}\": invalid UTF-8 text", disp))?;
    let real = std::fs::canonicalize(&target).unwrap_or(target.clone());
    let rdisp = real.to_string_lossy().to_string();
    let crlf = text.contains("\r\n");
    let norm = if crlf { text.replace("\r\n", "\n") } else { text.clone() };
    let (old_n, new_n) = if crlf { (old.replace("\r\n", "\n"), new.replace("\r\n", "\n")) } else { (old.to_string(), new.to_string()) };
    let count = norm.matches(old_n.as_str()).count();
    if count == 0 {
        return Err(format!("old_string was not found in \"{}\"", rdisp));
    }
    if count > 1 && !all {
        return Err(format!("old_string matched {} times in \"{}\"; provide a more specific old_string or set replace_all to true", count, rdisp));
    }
    let mut out = if all { norm.replace(old_n.as_str(), &new_n) } else { norm.replacen(old_n.as_str(), &new_n, 1) };
    if crlf {
        out = out.replace('\n', "\r\n");
    }
    std::fs::write(&target, out).map_err(|e| format!("cannot write \"{}\": {}", disp, e))?;
    record(ctx, &target);
    Ok(if all {
        format!("The file {} has been updated. All occurrences were successfully replaced.", rdisp)
    } else {
        format!("The file {} has been updated successfully.", rdisp)
    })
}
