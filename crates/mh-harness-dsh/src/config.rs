//! Harness configuration: what the dsh loop needs. Endpoints, keys, models and request dumps
//! belong to the provider; command-line and environment parsing belong to the binary.

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    /// Forward proxy for web_fetch (and https asset downloads); plain HTTP, absolute-form requests.
    pub proxy: Option<String>,
    /// Reasoning effort sent with every request: off | low | high | max.
    pub effort: String,
    pub max_tokens: u64,
    pub context_window: u64,
    pub workdir: PathBuf,
    /// MCP server configuration (`mcpServers` JSON): `off`, an http(s) URL or a file path.
    pub mcp_config: String,
    /// Bytes of base64 image data a request keeps (dsh's inline image budget); past it the oldest
    /// images are replaced by text in batches of half this size.
    pub image_budget: u64,
}

impl Default for Config {
    fn default() -> Config {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Config {
            proxy: None,
            effort: "high".into(),
            max_tokens: 256_000,
            context_window: 1_000_000,
            workdir: canonical_dir(&cwd).unwrap_or(cwd),
            mcp_config: "off".into(),
            image_budget: 2 << 20,
        }
    }
}

pub const EFFORTS: [&str; 4] = ["off", "low", "high", "max"];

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
