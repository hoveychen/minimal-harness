//! Account subcommands shared by every minimal-harness binary that offers the ChatGPT provider:
//!
//! ```text
//! <bin> login [--new] [--account CLIENT_ID] [--reconsent] [--no-browser]
//! <bin> accounts
//! <bin> models [--account CLIENT_ID]
//! <bin> refresh [--account CLIENT_ID]
//! <bin> logout [--account CLIENT_ID]
//! ```
//!
//! Profiles live in [`Store::default_dir`] (`MH_SIWC_HOME` overrides). Output never contains tokens.

use crate::net::CoreTransport;
use crate::{oauth, LoginOpts, Siwc, Store};
use std::time::Duration;

pub const COMMANDS: &[&str] = &["login", "accounts", "models", "refresh", "logout"];

pub const HELP: &str = "ChatGPT plan (Sign in with ChatGPT):
  login [--new] [--account ID] [--reconsent] [--no-browser]   sign in (opens the browser)
  accounts                                                    list saved accounts (* = active)
  models [--account ID]                                       the account's model list
  refresh [--account ID]                                      refresh the access token now
  logout [--account ID]                                       revoke and forget the tokens
  Profiles: ~/.config/minimal-harness/chatgpt (env MH_SIWC_HOME); proxy: env MH_LLM_PROXY";

/// Open the profile store with mh-core's HTTP/TLS client (`proxy`: forward proxy, if any).
pub fn open(proxy: Option<String>) -> Result<Siwc, String> {
    let ua = std::env::var("MH_USER_AGENT").ok().filter(|v| !v.is_empty());
    open_with(proxy, ua)
}

/// Open the profile store with optional forward proxy and custom User-Agent.
pub fn open_with(proxy: Option<String>, user_agent: Option<String>) -> Result<Siwc, String> {
    let dir = Store::default_dir().ok_or("cannot determine the config directory (set MH_SIWC_HOME)")?;
    let mut t = CoreTransport { proxy, ..Default::default() };
    if let Some(ua) = user_agent {
        t.user_agent = ua;
    }
    Ok(Siwc::new(Box::new(t), Store::new(dir)))
}

/// Run one subcommand (`args[0]` is its name). Returns the process exit status.
pub fn run(args: &[String], proxy: Option<String>) -> i32 {
    let flag = |f: &str| args.iter().any(|a| a == f);
    let opt = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    let siwc = match open(proxy) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    let acct = opt("--account");
    let acct = acct.as_deref();
    let res: crate::Result<()> = match args.first().map(|s| s.as_str()) {
        Some("login") => {
            let no_browser = flag("--no-browser");
            siwc.login(LoginOpts {
                new_account: flag("--new"),
                client_id: acct,
                reconsent: flag("--reconsent"),
                timeout: Duration::from_secs(600),
                open: &mut |url| !no_browser && oauth::open_browser(url),
                notice: &mut |m| eprintln!("{}", m),
            })
            .map(|p| {
                println!("signed in: {}", p.label());
                println!("  client_id: {}", p.client_id);
                println!("  scopes: {}", p.scopes.join(" "));
                println!("  ChatGPT plan usage: {}", if p.sharing() { "enabled" } else { "NOT granted (run login --reconsent)" });
                println!("  stored in: {}", siwc.store.dir.join("accounts").join(format!("{}.json", p.client_id)).display());
            })
        }
        Some("accounts") => siwc.store.list().map(|ps| {
            let active = siwc.store.active();
            if ps.is_empty() {
                println!("no saved accounts; run login");
            }
            for p in ps {
                let mark = if active.as_deref() == Some(&p.client_id) { "*" } else { " " };
                println!("{} {}  {}  {}  plan_usage={}", mark, p.client_id, p.email.as_deref().unwrap_or("-"), p.status, p.sharing());
            }
        }),
        Some("models") => siwc.models(acct).map(|ms| {
            for m in ms {
                println!("{}\t{}", m.slug, m.display_name);
            }
        }),
        Some("refresh") => siwc.refresh_now(acct).map(|p| println!("refreshed; access token valid until {}", crate::store::rfc3339(p.expires_at()))),
        Some("logout") => siwc.logout(acct).map(|ok| {
            if ok {
                println!("signed out; refresh token revoked")
            } else {
                println!("signed out locally; remote revocation NOT confirmed — you can disconnect the app in ChatGPT Settings")
            }
        }),
        _ => {
            eprintln!("{}", HELP);
            return 2;
        }
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{}", crate::provider::describe(&e));
            1
        }
    }
}
