//! Lightweight unified subscription OAuth credential crate for minimal-harness.
//!
//! Supports three subscription OAuth protocols with zero heavy dependencies (only `mh-core` + `std`):
//! * [`claude`] — Anthropic Claude OAuth (PKCE S256, JSON token exchange/refresh with token rotation, `/api/oauth/profile`).
//! * [`codex`] — OpenAI Codex native subscription OAuth (PKCE S256, localhost:1455 or manual paste, form exchange + JSON refresh, JWT claims).
//! * [`agy`] — Google Antigravity OAuth (PKCE S256, 9 scopes, form exchange/refresh with non-rotating refresh token, `id_token`/userinfo email).
//!
//! Credentials live under `~/.config/minimal-harness/<provider>/accounts/<id>.json` (0600, atomic rename)
//! with cross-process lock files `accounts/<id>.lock` serializing refreshes.

pub mod agy;
pub mod claude;
pub mod cli;
pub mod codex;
pub mod crypto;
pub mod error;
pub mod jwt;
pub mod net;
pub mod store;
pub mod transport;
#[cfg(test)]
mod tests;

pub use error::{Error, Result};
pub use mh_core::json;
pub use net::CoreTransport;
pub use store::{Account, AccountStatus, Provider, Store};
pub use transport::Transport;

/// Refresh when the access token has `<= 300` seconds remaining.
pub const REFRESH_MARGIN_SECS: u64 = 300;

/// Current Unix timestamp in seconds.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Open a URL in the system browser; returns `false` if no opener could be started.
pub fn open_browser(url: &str) -> bool {
    use std::process::{Command, Stdio};
    let mut c = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| true)
        .unwrap_or(false)
}

/// Dispatch an in-memory refresh for `account` according to `account.provider`.
pub fn refresh_account_with(account: &mut Account, transport: &dyn Transport, now: u64) -> Result<()> {
    match account.provider {
        Provider::Claude => claude::refresh_account(transport, account, now),
        Provider::Codex => codex::refresh_account(transport, account, now),
        Provider::Agy => agy::refresh_account(transport, account, now),
    }
}

/// Return a valid `Account` for `provider`, refreshing on-demand if remaining validity is
/// `<= REFRESH_MARGIN_SECS` (300s).
///
/// Acquires `accounts/<id>.lock` and re-reads the account from disk before refreshing to
/// prevent concurrent refresh races (critical for Claude's single-use rotating refresh tokens).
/// On a permanent refresh failure (`invalid_grant`, Codex 401 / `refresh_token_*`), marks the
/// persisted account `needs_reauth` before returning the error.
pub fn fresh_account(provider: Provider, account_selector: Option<&str>, transport: &dyn Transport) -> Result<Account> {
    let store = Store::for_provider(provider)?;
    fresh_account_in(&store, provider, account_selector, transport, unix_now)
}

/// Same as [`fresh_account`], with injectable [`Store`] and clock for deterministic tests.
pub fn fresh_account_in(
    store: &Store,
    provider: Provider,
    account_selector: Option<&str>,
    transport: &dyn Transport,
    clock: fn() -> u64,
) -> Result<Account> {
    let acct = store.resolve(account_selector)?;
    if acct.provider != provider {
        return Err(Error::new(
            "provider_mismatch",
            format!("account {:?} belongs to {}, expected {}", acct.id, acct.provider, provider),
        ));
    }
    if acct.status == AccountStatus::NeedsReauth || acct.access_token.is_empty() {
        return Err(Error::permanent(
            "needs_reauth",
            format!("{} needs re-authentication; run login again", acct.label()),
            None,
        ));
    }
    if !acct.needs_refresh(clock(), REFRESH_MARGIN_SECS) {
        return Ok(acct);
    }

    let _lock = store.lock(&acct.id)?;
    // Re-read from disk after acquiring the lock: another process may have already refreshed.
    let mut acct = store
        .load(&acct.id)?
        .ok_or_else(|| Error::new("unknown_account", format!("account {:?} disappeared", acct.id)))?;
    if acct.status == AccountStatus::NeedsReauth {
        return Err(Error::permanent(
            "needs_reauth",
            format!("{} needs re-authentication; run login again", acct.label()),
            None,
        ));
    }
    if !acct.needs_refresh(clock(), REFRESH_MARGIN_SECS) {
        return Ok(acct);
    }

    let now = clock();
    match refresh_account_with(&mut acct, transport, now) {
        Ok(()) => {
            store.save(&acct)?;
            Ok(acct)
        }
        Err(e) if e.is_permanent() => {
            acct.status = AccountStatus::NeedsReauth;
            acct.access_token.clear();
            acct.refresh_token = None;
            acct.saved_at = now;
            let _ = store.save(&acct);
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// Force an immediate locked refresh for `provider`, ignoring the expiry margin.
pub fn refresh_account(provider: Provider, account_selector: Option<&str>, transport: &dyn Transport) -> Result<Account> {
    let store = Store::for_provider(provider)?;
    refresh_account_in(&store, provider, account_selector, transport, unix_now)
}

/// Same as [`refresh_account`], with injectable [`Store`] and clock.
pub fn refresh_account_in(
    store: &Store,
    provider: Provider,
    account_selector: Option<&str>,
    transport: &dyn Transport,
    clock: fn() -> u64,
) -> Result<Account> {
    let acct = store.resolve(account_selector)?;
    if acct.provider != provider {
        return Err(Error::new(
            "provider_mismatch",
            format!("account {:?} belongs to {}, expected {}", acct.id, acct.provider, provider),
        ));
    }
    let _lock = store.lock(&acct.id)?;
    let mut acct = store
        .load(&acct.id)?
        .ok_or_else(|| Error::new("unknown_account", format!("account {:?} disappeared", acct.id)))?;
    let now = clock();
    match refresh_account_with(&mut acct, transport, now) {
        Ok(()) => {
            store.save(&acct)?;
            Ok(acct)
        }
        Err(e) if e.is_permanent() => {
            acct.status = AccountStatus::NeedsReauth;
            acct.access_token.clear();
            acct.refresh_token = None;
            acct.saved_at = now;
            let _ = store.save(&acct);
            Err(e)
        }
        Err(e) => Err(e),
    }
}
