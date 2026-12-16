//! Account and model subcommands shared by minimal-harness binaries offering the
//! ChatGPT / Codex subscription provider:
//!
//! ```text
//! <bin> login [--no-browser] [--manual]
//! <bin> accounts [use <ID|EMAIL>]
//! <bin> models [--account ID]
//! <bin> refresh [--account ID]
//! <bin> logout [--account ID]
//! ```
//!
//! `login`, `accounts`, `refresh` and `logout` delegate directly to [`mh_auth::cli`]
//! (`Provider::Codex`); `models` queries `GET {base_url}/models`.
//! Output never contains tokens.

use crate::{AuthProvider, CoreTransport, Siwc, Store};
use std::time::Duration;

pub const COMMANDS: &[&str] = &["login", "accounts", "models", "refresh", "logout"];

pub const HELP: &str = "ChatGPT / Codex subscription (OAuth via mh-auth):
  login [--no-browser] [--manual]     sign in via Codex OAuth (localhost:1455 or manual paste)
  accounts [use <ID|EMAIL>]           list saved accounts (* = active) or switch active
  models [--account ID]               list available models from the Codex backend
  refresh [--account ID]              refresh the access token now
  logout [--account ID]               remove saved credentials
  Store: ~/.config/minimal-harness/codex (env MH_AUTH_HOME / MH_AUTH_CODEX_HOME); proxy: env MH_LLM_PROXY";

/// Open the Codex subscription client with mh-core's HTTP/TLS transport (`proxy`: forward proxy, if any).
pub fn open(proxy: Option<String>) -> Result<Siwc, String> {
    open_with(proxy, None)
}

/// Open the Codex subscription client with optional forward proxy and custom User-Agent.
pub fn open_with(proxy: Option<String>, user_agent: Option<String>) -> Result<Siwc, String> {
    let base_url = std::env::var("MH_CODEX_BASE_URL").ok().filter(|v| !v.is_empty());
    open_with_base_url(proxy, user_agent, base_url)
}

/// Open the Codex subscription client with optional forward proxy, User-Agent, and base URL override.
pub fn open_with_base_url(
    proxy: Option<String>,
    user_agent: Option<String>,
    base_url: Option<String>,
) -> Result<Siwc, String> {
    let store = Store::for_provider(AuthProvider::Codex).map_err(|e| e.to_string())?;
    let mut t = CoreTransport::from_env(proxy, user_agent);
    t.timeout = Duration::from_secs(300);
    let mut siwc = Siwc::new(Box::new(t), store);
    if let Some(url) = base_url.filter(|u| !u.is_empty()) {
        siwc.base_url = url;
    }
    Ok(siwc)
}

/// Run one subcommand (`args[0]` is its name). Returns the process exit status.
pub fn run(args: &[String], proxy: Option<String>) -> i32 {
    match args.first().map(|s| s.as_str()) {
        Some(c) if mh_auth::cli::COMMANDS.contains(&c) => mh_auth::cli::run(AuthProvider::Codex, args, proxy),
        Some("models") => {
            let siwc = match open(proxy) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("{}", e);
                    return 1;
                }
            };
            run_with(args, &siwc)
        }
        _ => {
            eprintln!("{}", HELP);
            2
        }
    }
}

/// Run one subcommand against an explicit [`Siwc`] instance (useful for tests).
pub fn run_with(args: &[String], siwc: &Siwc) -> i32 {
    let opt = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    match args.first().map(|s| s.as_str()) {
        Some(c) if mh_auth::cli::COMMANDS.contains(&c) => {
            mh_auth::cli::run_with(AuthProvider::Codex, args, &siwc.store, &*siwc.transport)
        }
        Some("models") => {
            let acct = opt("--account");
            match siwc.models(acct.as_deref()) {
                Ok(ms) => {
                    for m in ms {
                        println!("{}\t{}", m.slug, m.display_name);
                    }
                    0
                }
                Err(e) => {
                    eprintln!("{}", crate::provider::describe(&e));
                    1
                }
            }
        }
        _ => {
            eprintln!("{}", HELP);
            2
        }
    }
}
