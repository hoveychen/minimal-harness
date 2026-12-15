//! Computer use: Cua Driver (trycua/cua `cua-driver`, Cua AI's signed app on macOS) run as an MCP
//! server over stdio (`cua-driver mcp`) and registered with every conversation as the host server
//! `cua-driver-mcp` (`mh_mcp::CUA`, the name dsh's computer-use plugin uses). Optional: each harness
//! binary has a `cua` feature (off by default, outside the 1 MiB budget) that pulls this crate in and
//! adds `--cua-driver auto|off|PATH` (env `MH_CUA_DRIVER`).
//!
//! Which driver (as agent-dongle's `mcp::resolve` / `mcp::candidates`):
//! - `auto`: the first executable of `candidates()`. macOS: /Applications/CuaDriver.app, then
//!   ~/Library/Application Support/Agent Dongle/CuaDriver.app (dongle's pinned copy),
//!   ~/Applications/CuaDriver.app, ~/.local/bin/cua-driver; then `cua-driver` on PATH everywhere.
//!   Windows / Linux: dongle's download (`%LOCALAPPDATA%\Agent Dongle\cua-driver\`,
//!   `$XDG_DATA_HOME/agent-dongle/cua-driver/`), then PATH. None found: no computer use, silently.
//! - `off` / `none` / empty: none.
//! - a path: that executable (a host such as dongle passes the copy it manages).
//!
//! The driver is resolved and connected once per process, at the first conversation, and shared by
//! all of them (and their subagents). Nothing is downloaded here: installing a driver is the host's
//! or the user's business.
//!
//! macOS permissions: Accessibility and Screen Recording, granted to CuaDriver.app itself (macOS keys
//! them on the app's code identity), not to this binary or its terminal. `cua-driver mcp` only knows
//! how to start its daemon from /Applications, so for a driver inside any `.app` bundle the daemon is
//! started first through LaunchServices (`open -n -g -a <app> --args serve`), which is what makes
//! macOS attribute it to the app. Windows / Linux need no grants.

use mh_mcp::{Mcp, Spec, CUA};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The driver executable's file name.
pub const EXE: &str = if cfg!(windows) { "cua-driver.exe" } else { "cua-driver" };

/// Environment for every cua-driver process we start (cua-driver-rs `telemetry.rs`
/// `effective_enabled`, docs/cua-driver/guides/operate.mdx): no usage telemetry, no update check.
pub const QUIET_ENV: [(&str, &str); 2] = [("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false"), ("CUA_DRIVER_RS_UPDATE_CHECK", "false")];

/// The `cua` feature's lines of a binary's `--help`.
pub const HELP: &str = "Computer use (cua feature):
  --cua-driver auto|off|PATH
                        Cua Driver (`cua-driver mcp`) as MCP server cua-driver-mcp; auto finds an
                        installed one, else none (default auto)            env MH_CUA_DRIVER";

/// The default `--cua-driver`.
pub const DEFAULT: &str = "auto";

/// The setting `register` was given, and the driver it resolved to (`None` until the first
/// conversation; `Some(None)` when there is none).
static SETTING: Mutex<String> = Mutex::new(String::new());
static DRIVER: Mutex<Option<Option<Arc<Mcp>>>> = Mutex::new(None);

/// Make Cua Driver (per `setting`: `auto`, `off`, or a path) a host server of every conversation
/// `mh_mcp::session` puts together from now on. Call once, before the first session.
pub fn register(setting: &str) {
    *SETTING.lock().unwrap() = setting.to_string();
    *DRIVER.lock().unwrap() = None;
    mh_mcp::set_host(host);
}

fn host() -> Vec<Arc<Mcp>> {
    let setting = SETTING.lock().unwrap().clone();
    driver(&setting).into_iter().collect()
}

/// The connected driver for `setting`, resolved and connected once per process.
pub fn driver(setting: &str) -> Option<Arc<Mcp>> {
    if is_off(setting) {
        return None;
    }
    let mut g = DRIVER.lock().unwrap();
    if let Some(v) = g.as_ref() {
        return v.clone();
    }
    let v = resolve(setting).and_then(|exe| {
        ensure_daemon(&exe);
        let t = Instant::now();
        match Mcp::start(CUA, spec(&exe), None) {
            Ok(m) => {
                eprintln!("minimal-harness: cua-driver: {} ({} tools, {} ms)", exe.display(), m.tools.len(), t.elapsed().as_millis());
                Some(Arc::new(m))
            }
            Err(e) => {
                eprintln!("minimal-harness: cua-driver: {}: {}; computer use off", exe.display(), e);
                None
            }
        }
    });
    *g = Some(v.clone());
    v
}

/// How the driver's server is reached: `<exe> mcp` over stdio, with `QUIET_ENV`.
pub fn spec(exe: &Path) -> Spec {
    Spec::Stdio { command: exe.to_string_lossy().into_owned(), args: vec!["mcp".into()], env: QUIET_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
}

pub fn is_off(setting: &str) -> bool {
    matches!(setting, "off" | "none" | "")
}

/// The executable `setting` names (for `auto`, the first candidate present; None when none is).
pub fn resolve(setting: &str) -> Option<PathBuf> {
    match setting {
        s if is_off(s) => None,
        "auto" => candidates().into_iter().find(|p| is_exe(p)),
        p => Some(PathBuf::from(p)),
    }
}

fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"].iter().find_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from))
}

/// Candidate executables in preference order (agent-dongle's, so a copy dongle installed is found).
pub fn candidates() -> Vec<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut v = Vec::new();
    if cfg!(target_os = "macos") {
        v.push(PathBuf::from("/Applications/CuaDriver.app/Contents/MacOS/cua-driver"));
        if let Some(home) = home_dir() {
            v.push(home.join("Library/Application Support/Agent Dongle/CuaDriver.app/Contents/MacOS/cua-driver"));
            v.push(home.join("Applications/CuaDriver.app/Contents/MacOS/cua-driver"));
            v.push(home.join(".local/bin/cua-driver"));
        }
    } else if cfg!(windows) {
        if let Some(d) = env("LOCALAPPDATA").or_else(|| home_dir().map(|h| h.join("AppData").join("Local"))) {
            v.push(d.join("Agent Dongle").join("cua-driver").join(EXE));
        }
    } else if let Some(d) = env("XDG_DATA_HOME").or_else(|| home_dir().map(|h| h.join(".local/share"))) {
        v.push(d.join("agent-dongle").join("cua-driver").join(EXE));
    }
    if let Some(path) = std::env::var_os("PATH") {
        v.extend(std::env::split_paths(&path).map(|d| d.join(EXE)));
    }
    v
}

#[cfg(unix)]
fn is_exe(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(not(unix))]
fn is_exe(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// The app bundle around `exe` (`<X>.app/Contents/MacOS/<exe>`, a symlink followed first).
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let app = exe.parent()?.parent()?.parent()?;
    if app.extension().map(|e| e == "app").unwrap_or(false) {
        Some(app.to_path_buf())
    } else {
        None
    }
}

fn driver_cmd(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.envs(QUIET_ENV);
    c
}

/// macOS, a driver inside an app bundle: start its daemon through LaunchServices unless one runs
/// (`<exe> status` exits 0), waiting up to 10 s. A LaunchServices launch does not inherit our
/// environment, hence `open --env` for `QUIET_ENV`. Elsewhere nothing to do.
pub fn ensure_daemon(exe: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let app = match bundle_of(exe) {
        Some(a) => a,
        None => return,
    };
    let running = || driver_cmd(exe).arg("status").output().map(|o| o.status.success()).unwrap_or(false);
    if running() {
        return;
    }
    let t = Instant::now();
    let mut open = Command::new("/usr/bin/open");
    open.args(["-n", "-g"]);
    for (k, v) in QUIET_ENV {
        open.arg("--env").arg(format!("{}={}", k, v));
    }
    if open.arg("-a").arg(&app).args(["--args", "serve"]).status().map(|s| s.success()).unwrap_or(false) {
        while t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(200));
            if running() {
                eprintln!("minimal-harness: cua-driver daemon started from {} in {} ms", app.display(), t.elapsed().as_millis());
                return;
            }
        }
    }
    eprintln!("minimal-harness: cua-driver daemon from {} did not start", app.display());
}

#[cfg(test)]
mod tests;
