//! Configuration: defaults < `dongle-agent.conf` next to the executable (key = value) < env < flags.

use crate::llm::Protocol;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub protocol: Protocol,
    /// Forward proxy for web_fetch (and https asset downloads); plain HTTP, absolute-form requests.
    pub proxy: Option<String>,
    /// Optional proxy for LLM traffic (normally empty: base_url is the device gateway itself).
    pub llm_proxy: Option<String>,
    pub effort: String,
    pub max_tokens: u64,
    pub context_window: u64,
    pub workdir: PathBuf,
    /// Where lazily loaded UI assets come from: an http(s) URL prefix or a local directory.
    pub asset_base: String,
    pub cache_dir: PathBuf,
    pub port: u16,
    pub open_browser: bool,
    pub dump_requests: Option<String>,
    /// Device mode: `auto` (on when started from an .app bundle), `off`, or the device's host/IP.
    pub device: String,
    /// Cua Driver for computer use: `auto` (look in the usual places, macOS only), `off`, or a path.
    pub cua_driver: String,
    /// MCP server configuration (`mcpServers` JSON): `auto` (device mode: the device's `/api/mcp`;
    /// otherwise none), `off`, an http(s) URL or a file path.
    pub mcp_config: String,
    /// CDN that serves our Cua Driver package (`<cdn>/cua-driver/<version>/...`; https goes through `proxy`).
    pub cdn: String,
    /// Bytes of base64 image data a request keeps (dsh's inline image budget, scaled to the device's
    /// uplink); past it the oldest images are replaced by text in batches of half this size.
    pub image_budget: u64,
    /// Keys set by the config file, env or flags (device mode leaves these alone).
    pub explicit: Vec<String>,
}

impl Config {
    pub fn load(args: &[String]) -> Result<(Config, Vec<String>), String> {
        let tmp = std::env::temp_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let home = home_dir();
        // Double-clicked binaries usually start in "/" (macOS Finder) — fall back to $HOME then.
        let workdir = if cwd.parent().is_none() { home.clone().unwrap_or(cwd) } else { cwd };
        let mut c = Config {
            base_url: "http://10.254.199.1:8080/anthropic".into(),
            api_key: "sk-dongle-gateway-injects-the-real-key".into(),
            model: "deepseek-flash".into(),
            protocol: Protocol::Messages,
            proxy: Some("http://10.254.199.1:3128".into()),
            llm_proxy: None,
            effort: "high".into(),
            max_tokens: 256_000,
            context_window: 1_000_000,
            workdir,
            asset_base: "http://10.254.199.1:8080/agent-ui/".into(),
            cache_dir: tmp.join("dongle-agent-cache"),
            port: 0,
            open_browser: true,
            dump_requests: None,
            device: "auto".into(),
            cua_driver: "auto".into(),
            mcp_config: "auto".into(),
            cdn: "https://www.eternizedlab.com/dongle".into(),
            image_budget: 2 << 20,
            explicit: Vec::new(),
        };
        let mut kv: Vec<(String, String)> = Vec::new();
        // Device mode re-executes a temp copy of the binary; the config file stays next to the original.
        let exe = std::env::var_os("DONGLE_ORIG_EXE").map(PathBuf::from).or_else(|| std::env::current_exe().ok());
        if let Some(dir) = exe.and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            // In an .app bundle the file lives in Contents/Resources (Contents/MacOS may hold only code).
            let conf = [dir.join("dongle-agent.conf"), dir.join("../Resources/dongle-agent.conf")].into_iter().find(|p| p.exists());
            if let Some(s) = conf.and_then(|p| std::fs::read_to_string(p).ok()) {
                for line in s.lines() {
                    let l = line.trim();
                    if l.starts_with('#') {
                        continue;
                    }
                    if let Some((k, v)) = l.split_once('=') {
                        kv.push((k.trim().to_string(), v.trim().to_string()));
                    }
                }
            }
        }
        for (env, key) in [
            ("DONGLE_BASE_URL", "base_url"),
            ("DEEPSEEK_BASE_URL", "base_url"),
            ("DEEPSEEK_API_KEY", "api_key"),
            ("DONGLE_MODEL", "model"),
            ("DONGLE_PROTOCOL", "protocol"),
            ("DONGLE_PROXY", "proxy"),
            ("DONGLE_LLM_PROXY", "llm_proxy"),
            ("DONGLE_EFFORT", "effort"),
            ("DONGLE_ASSET_BASE", "asset_base"),
            ("DONGLE_CACHE_DIR", "cache_dir"),
            ("DONGLE_PORT", "port"),
            ("DONGLE_DUMP_REQUESTS", "dump_requests"),
            ("DONGLE_DEVICE", "device"),
            ("DONGLE_CUA_DRIVER", "cua_driver"),
            ("DONGLE_MCP_CONFIG", "mcp_config"),
            ("DONGLE_CDN", "cdn"),
            ("DONGLE_IMAGE_BUDGET", "image_budget"),
        ] {
            if let Ok(v) = std::env::var(env) {
                kv.push((key.into(), v));
            }
        }
        let mut rest = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if let Some(k) = a.strip_prefix("--") {
                if k == "no-browser" {
                    kv.push(("open_browser".into(), "false".into()));
                } else if let Some((k, v)) = k.split_once('=') {
                    kv.push((k.replace('-', "_"), v.into()));
                } else if i + 1 < args.len() {
                    kv.push((k.replace('-', "_"), args[i + 1].clone()));
                    i += 1;
                } else {
                    return Err(format!("missing value for --{}", k));
                }
            } else {
                rest.push(a.clone());
            }
            i += 1;
        }
        let opt = |v: String| if v.is_empty() || v == "none" { None } else { Some(v) };
        for (k, v) in kv {
            c.explicit.push(k.clone());
            match k.as_str() {
                "base_url" => c.base_url = v,
                "api_key" => c.api_key = v,
                "model" => c.model = v,
                "protocol" => {
                    c.protocol = match v.as_str() {
                        "messages" | "anthropic" => Protocol::Messages,
                        "chat" | "openai" => Protocol::Chat,
                        _ => return Err(format!("unknown protocol {}", v)),
                    }
                }
                "proxy" => c.proxy = opt(v),
                "llm_proxy" => c.llm_proxy = opt(v),
                "effort" => c.effort = v,
                "max_tokens" => c.max_tokens = v.parse().map_err(|_| "bad max_tokens")?,
                "context_window" => c.context_window = v.parse().map_err(|_| "bad context_window")?,
                "workdir" => c.workdir = PathBuf::from(v),
                "asset_base" => c.asset_base = v,
                "cache_dir" => c.cache_dir = PathBuf::from(v),
                "port" => c.port = v.parse().map_err(|_| "bad port")?,
                "open_browser" => c.open_browser = v != "false" && v != "0",
                "dump_requests" => c.dump_requests = opt(v),
                "device" => c.device = v,
                "cua_driver" => c.cua_driver = v,
                "mcp_config" => c.mcp_config = v,
                "cdn" => c.cdn = v,
                "image_budget" => c.image_budget = v.parse().map_err(|_| "bad image_budget")?,
                _ => return Err(format!("unknown option {}", k)),
            }
        }
        if !["off", "low", "high", "max"].contains(&c.effort.as_str()) {
            return Err(format!("effort must be off|low|high|max, got {}", c.effort));
        }
        c.workdir = canonical_dir(&c.workdir).unwrap_or(c.workdir);
        Ok((c, rest))
    }
}

/// The user's home directory: HOME, else USERPROFILE (Windows).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

/// `fs::canonicalize` in the form people and the model know: on Windows it returns verbatim paths
/// (`\\?\C:\x`, `\\?\UNC\srv\share`), which become `C:\x` and `\\srv\share`.
pub fn canonical_dir(p: &std::path::Path) -> std::io::Result<PathBuf> {
    let c = std::fs::canonicalize(p)?;
    if cfg!(windows) {
        return Ok(plain_windows_path(&c.to_string_lossy()).map(PathBuf::from).unwrap_or(c));
    }
    Ok(c)
}

fn plain_windows_path(s: &str) -> Option<String> {
    if let Some(r) = s.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{}", r));
    }
    let r = s.strip_prefix(r"\\?\")?;
    let b = r.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some(r.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod path_tests {
    #[test]
    fn plain_windows_paths() {
        assert_eq!(super::plain_windows_path(r"\\?\C:\Users\a b").as_deref(), Some(r"C:\Users\a b"));
        assert_eq!(super::plain_windows_path(r"\\?\UNC\srv\share\x").as_deref(), Some(r"\\srv\share\x"));
        assert_eq!(super::plain_windows_path(r"\\?\Volume{x}\a"), None);
        assert_eq!(super::plain_windows_path(r"C:\x"), None);
    }
}
