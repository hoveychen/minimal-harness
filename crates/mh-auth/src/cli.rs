//! Reusable CLI subcommand skeleton (`login`, `accounts`, `refresh`, `logout`)
//! shared by downstream minimal-harness binaries.
//!
//! Output never prints access_token, refresh_token, or id_token values.

use crate::error::{Error, Result};
use crate::net::CoreTransport;
use crate::store::{rfc3339, Account, Provider, Store};
use crate::transport::Transport;
use crate::{agy, claude, codex, open_browser, refresh_account_in, unix_now};
use std::io::{self, Write};
use std::time::Duration;

pub const COMMANDS: &[&str] = &["login", "accounts", "refresh", "logout"];

pub fn help(provider: Provider) -> String {
    let extra = if provider == Provider::Codex { " [--manual]" } else { "" };
    format!(
        "{p} subscription auth:\n\
         \x20 login [--no-browser]{extra}         sign in via OAuth\n\
         \x20 accounts [use <ID|EMAIL>]     list saved accounts (* = active) or switch active\n\
         \x20 refresh [--account ID]        refresh the access token now\n\
         \x20 logout [--account ID]         remove saved credentials\n\
         \x20 Store: ~/.config/minimal-harness/{p} (env MH_AUTH_HOME / {env})",
        p = provider.as_str(),
        extra = extra,
        env = provider.env_override(),
    )
}

/// Run a subcommand (`args[0]` is one of `login` / `accounts` / `refresh` / `logout`)
/// using the default `Store::for_provider` and `CoreTransport::from_env`.
pub fn run(provider: Provider, args: &[String], proxy: Option<String>) -> i32 {
    let store = match Store::for_provider(provider) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    let transport = CoreTransport::from_env(proxy, None);
    run_with(provider, args, &store, &transport)
}

/// Run a subcommand with an explicit `Store` and `Transport`.
pub fn run_with(provider: Provider, args: &[String], store: &Store, transport: &dyn Transport) -> i32 {
    let flag = |f: &str| args.iter().any(|a| a == f);
    let opt = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    let acct_sel = opt("--account");

    let res: Result<()> = match args.first().map(String::as_str) {
        Some("login") => login_cmd(provider, store, transport, flag("--no-browser"), flag("--manual")).map(|a| {
            println!("signed in ({}): {}", provider, a.label());
            println!("  id: {}", a.id);
            if let Some(aid) = &a.account_id {
                println!("  account_id: {}", aid);
            }
            if a.expires_at > 0 {
                println!("  expires_at: {}", rfc3339(a.expires_at));
            }
            if let Ok(p) = store.account_path(&a.id) {
                println!("  stored in: {}", p.display());
            }
        }),
        Some("accounts") => {
            let use_target = opt("--use").or_else(|| {
                if args.get(1).map(String::as_str) == Some("use") {
                    args.get(2).cloned()
                } else {
                    None
                }
            });
            accounts_cmd(store, use_target.as_deref())
        }
        Some("refresh") => refresh_account_in(store, provider, acct_sel.as_deref(), transport, unix_now).map(|a| {
            if a.expires_at > 0 {
                println!("refreshed {}; valid until {}", a.label(), rfc3339(a.expires_at));
            } else {
                println!("refreshed {}", a.label());
            }
        }),
        Some("logout") => logout_cmd(store, acct_sel.as_deref()),
        _ => {
            eprintln!("{}", help(provider));
            return 2;
        }
    };

    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {}", e);
            1
        }
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    eprint!("{}", prompt);
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error::new("io_error", format!("reading stdin: {}", e)))?;
    Ok(line.trim().to_string())
}

fn open_or_print(url: &str, no_browser: bool) {
    if !no_browser && open_browser(url) {
        eprintln!("Opened the browser. If it did not open, visit:\n  {}", url);
    } else {
        eprintln!("Open this URL in your browser to sign in:\n  {}", url);
    }
}

pub fn login_cmd(
    provider: Provider,
    store: &Store,
    transport: &dyn Transport,
    no_browser: bool,
    manual: bool,
) -> Result<Account> {
    let now = unix_now();
    let acct = match provider {
        Provider::Claude => {
            let attempt = claude::Attempt::new()?;
            let url = attempt.authorize_url();
            open_or_print(&url, no_browser);
            let pasted = prompt_line("Paste the authorization code (code#state): ")?;
            claude::complete_login(transport, &attempt, &pasted, now)?
        }
        Provider::Codex => {
            let attempt = codex::Attempt::new()?;
            let url = attempt.authorize_url();
            let code = if manual {
                open_or_print(&url, no_browser);
                let pasted = prompt_line("Paste the callback URL (or code#state): ")?;
                codex::verify_pasted_code(&pasted, &attempt.state)?
            } else {
                match codex::CallbackServer::bind_default() {
                    Ok(server) => {
                        open_or_print(&url, no_browser);
                        eprintln!("Waiting for callback on {} ...", codex::REDIRECT_URI);
                        server.wait(&attempt.state, Duration::from_secs(600))?
                    }
                    Err(e) => {
                        eprintln!("Could not bind {} ({}); falling back to manual paste.", codex::REDIRECT_URI, e.message);
                        open_or_print(&url, no_browser);
                        let pasted = prompt_line("Paste the callback URL (or code#state): ")?;
                        codex::verify_pasted_code(&pasted, &attempt.state)?
                    }
                }
            };
            codex::complete_login(transport, &attempt.pkce.verifier, &code, now)?
        }
        Provider::Agy => {
            let attempt = agy::Attempt::new()?;
            let url = attempt.authorize_url();
            open_or_print(&url, no_browser);
            let pasted = prompt_line("Paste the authorization code (or callback URL): ")?;
            agy::complete_login(transport, &attempt, &pasted, now)?
        }
    };

    store.save(&acct)?;
    store.set_active(&acct.id)?;
    Ok(acct)
}

pub fn accounts_cmd(store: &Store, use_selector: Option<&str>) -> Result<()> {
    if let Some(sel) = use_selector {
        let acct = store.resolve(Some(sel))?;
        store.set_active(&acct.id)?;
        println!("active account set to {} ({})", acct.id, acct.label());
        return Ok(());
    }
    let accounts = store.list()?;
    let active = store.active();
    if accounts.is_empty() {
        println!("no saved accounts; run login");
        return Ok(());
    }
    for a in accounts {
        let mark = if active.as_deref() == Some(a.id.as_str()) { "*" } else { " " };
        let exp = if a.expires_at > 0 { rfc3339(a.expires_at) } else { "-".into() };
        println!(
            "{} {}  {}  {}  {}  expires={}",
            mark,
            a.id,
            a.email.as_deref().unwrap_or("-"),
            a.plan.as_deref().unwrap_or("-"),
            a.status,
            exp
        );
    }
    Ok(())
}

pub fn logout_cmd(store: &Store, selector: Option<&str>) -> Result<()> {
    let acct = store.resolve(selector)?;
    store.delete(&acct.id)?;
    println!("logged out: {} ({})", acct.id, acct.label());
    Ok(())
}
