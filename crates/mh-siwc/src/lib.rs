//! Sign in with ChatGPT (SIWC) client for minimal-harness, implemented from OpenAI's public
//! documentation (<https://developers.openai.com/siwc>, "ChatGPT plan usage" section):
//!
//! * first sign-in registers **minimal-harness** itself via `client_id=dynamic_agent_client` +
//!   `agent_name_hint=minimal-harness` + this host's `ext_agent_host_id`; the issued client id is
//!   saved and reused. No other application's client id is used.
//! * tokens are stored only on this machine (0600 files), see [`store`].
//! * usage is subject to <https://openai.com/policies/sign-in-with-chatgpt-terms/>: personal use of
//!   the signed-in user's own plan; do not charge for access or share credentials between users.
//!
//! Zero dependencies; HTTP(S) goes through an injected [`transport::Transport`].

pub mod cli;
pub mod crypto;
pub mod error;
pub use mh_core::json;
pub mod jwt;
pub mod net;
pub mod oauth;
pub mod provider;
pub mod responses;
pub mod store;
pub mod transport;
#[cfg(test)]
mod tests;

pub use error::{Error, Result};
pub use store::{Profile, Store};
pub use transport::Transport;

use json::Json;
use std::time::Duration;

/// Refresh when the access token has less than this many seconds left. The docs only say
/// "near access-token expiry"; 5 minutes is our choice.
pub const REFRESH_MARGIN: u64 = 300;

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub struct Siwc {
    pub transport: Box<dyn Transport>,
    pub store: Store,
    pub clock: fn() -> u64,
}

pub struct LoginOpts<'a> {
    /// Register a new ChatGPT account even if saved ones exist.
    pub new_account: bool,
    /// Re-authorize this saved registration (issued client id); default: the active one.
    pub client_id: Option<&'a str>,
    pub reconsent: bool,
    pub timeout: Duration,
    /// Called with the authorization URL; return true if a browser was opened.
    pub open: &'a mut dyn FnMut(&str) -> bool,
    /// Progress messages for the user (never contains tokens).
    pub notice: &'a mut dyn FnMut(&str),
}

impl Siwc {
    pub fn new(transport: Box<dyn Transport>, store: Store) -> Siwc {
        Siwc { transport, store, clock: unix_now }
    }

    fn t(&self) -> &dyn Transport {
        &*self.transport
    }

    /// Full browser sign-in. Returns the saved, active profile.
    pub fn login(&self, o: LoginOpts) -> Result<Profile> {
        let host_id = self.store.host_id()?;
        let prev = if o.new_account {
            None
        } else {
            match o.client_id.map(String::from).or_else(|| self.store.active()) {
                Some(id) => Some(self.store.load(&id)?.ok_or_else(|| Error::new("unknown_account", format!("no saved account {}", id)))?),
                None => None,
            }
        };
        let disc = oauth::discover(self.t())?;
        let server = oauth::CallbackServer::bind(oauth::PREFERRED_PORT)?;
        let attempt = oauth::Attempt::new(server.port, prev.as_ref().map(|p| p.client_id.clone()), host_id.clone())?;
        let url = oauth::authorize_url(
            &attempt,
            &oauth::Hints {
                id_token_hint: prev.as_ref().and_then(|p| p.id_token.as_deref()),
                login_hint: prev.as_ref().and_then(|p| p.email.as_deref()),
                reconsent: o.reconsent,
            },
        );
        match &prev {
            Some(p) => (o.notice)(&format!("Signing in again to {}", p.label())),
            None => (o.notice)("Registering minimal-harness with a new ChatGPT account"),
        }
        if !(o.open)(&url) {
            (o.notice)("Could not open a browser. Open this URL to continue:");
            (o.notice)(&url);
        } else {
            (o.notice)(&format!("Opened the browser; waiting for the callback on {} …", attempt.redirect_uri));
        }
        let cb = server.wait(&attempt, o.timeout)?;

        // Save the issued client id before exchanging the code, so a retry reuses it
        // instead of registering a second client.
        if prev.is_none() {
            if self.store.load(&cb.client_id)?.is_none() {
                self.store.save(&Profile {
                    client_id: cb.client_id.clone(),
                    ext_agent_host_id: host_id.clone(),
                    status: "pending".into(),
                    issuer: jwt::ISSUER.into(),
                    ..Default::default()
                })?;
            }
            self.store.set_active(&cb.client_id)?;
        }

        let tok = oauth::exchange_code(self.t(), &cb, &attempt)?;
        let now = (self.clock)();
        let idt = tok.id_token.as_deref().ok_or_else(|| Error::new("invalid_id_token", "token response has no id_token"))?;
        let keys = oauth::fetch_jwks(self.t(), &disc)?;
        let claims = jwt::verify_id_token(idt, &keys, &jwt::Expect { client_id: &cb.client_id, nonce: Some(&attempt.nonce), now })?;
        let sub = claims.str("sub").unwrap_or_default().to_string();
        let existing = self.store.load(&cb.client_id)?;
        if let Some(old) = existing.as_ref().and_then(|p| p.subject.as_deref()) {
            if old != sub {
                return Err(Error::new("account_mismatch", "signed in as a different ChatGPT account than the selected registration"));
            }
        }
        let prof = Profile {
            client_id: cb.client_id.clone(),
            ext_agent_host_id: host_id,
            status: "connected".into(),
            email: claims.str("email").map(String::from),
            name: claims.str("name").map(String::from),
            issuer: jwt::ISSUER.into(),
            subject: Some(sub),
            id_token: Some(idt.to_string()),
            access_token: Some(tok.access_token),
            refresh_token: tok.refresh_token,
            token_type: Some(tok.token_type),
            expires_in: tok.expires_in,
            scopes: tok.scopes,
            saved_at: now,
            earliest_refresh_at: tok.earliest_refresh_at,
        };
        self.store.save(&prof)?;
        self.store.set_active(&prof.client_id)?;
        Ok(prof)
    }

    fn select(&self, client_id: Option<&str>) -> Result<Profile> {
        let id = client_id
            .map(String::from)
            .or_else(|| self.store.active())
            .ok_or_else(|| Error::new("not_signed_in", "no ChatGPT account; run login first"))?;
        self.store.load(&id)?.ok_or_else(|| Error::new("unknown_account", format!("no saved account {}", id)))
    }

    /// Return the account with a usable access token, refreshing (serialized across processes)
    /// when it is near expiry. Terminal refresh errors clear the tokens (sign in again).
    pub fn ensure_fresh(&self, client_id: Option<&str>) -> Result<Profile> {
        let p = self.select(client_id)?;
        if p.status != "connected" || p.access_token.is_none() {
            return Err(Error::new("not_signed_in", format!("{} is {}; run login", p.label(), p.status)));
        }
        if (self.clock)() + REFRESH_MARGIN < p.expires_at() {
            return Ok(p);
        }
        let _lock = self.store.lock(&p.client_id)?;
        // Another process may have refreshed while we waited for the lock.
        let p = self.select(Some(&p.client_id))?;
        if (self.clock)() + REFRESH_MARGIN < p.expires_at() {
            return Ok(p);
        }
        self.refresh_locked(p)
    }

    fn refresh_locked(&self, mut p: Profile) -> Result<Profile> {
        let rt = p.refresh_token.clone().ok_or_else(|| Error::new("invalid_grant", "no refresh token; sign in again"))?;
        let tok = match oauth::refresh(self.t(), &p.client_id, &rt, &p.scopes) {
            Ok(t) => t,
            Err(e) if e.is_terminal_refresh() => {
                p.access_token = None;
                p.refresh_token = None;
                p.status = "expired".into();
                self.store.save(&p)?;
                return Err(Error::new(&e.code, format!("ChatGPT connection expired ({}); run login again", e.message)));
            }
            Err(e) => return Err(e),
        };
        let now = (self.clock)();
        if let Some(idt) = &tok.id_token {
            let disc = oauth::discover(self.t())?;
            let keys = oauth::fetch_jwks(self.t(), &disc)?;
            let c = jwt::verify_id_token(idt, &keys, &jwt::Expect { client_id: &p.client_id, nonce: None, now })?;
            if c.str("sub") != p.subject.as_deref() {
                return Err(Error::new("account_mismatch", "refreshed ID token belongs to a different account"));
            }
            p.id_token = Some(idt.clone());
            if let Some(e) = c.str("email") {
                p.email = Some(e.into());
            }
        }
        // Replace access token, expiry, scopes and rotating refresh token together.
        p.access_token = Some(tok.access_token);
        p.refresh_token = tok.refresh_token.or(p.refresh_token);
        p.token_type = Some(tok.token_type);
        p.expires_in = tok.expires_in;
        p.scopes = tok.scopes;
        p.saved_at = now;
        p.earliest_refresh_at = tok.earliest_refresh_at;
        self.store.save(&p)?;
        Ok(p)
    }

    /// Force a refresh now (ignores the expiry margin).
    pub fn refresh_now(&self, client_id: Option<&str>) -> Result<Profile> {
        let p = self.select(client_id)?;
        let _lock = self.store.lock(&p.client_id)?;
        let p = self.select(Some(&p.client_id))?;
        self.refresh_locked(p)
    }

    /// Sign out: revoke the refresh token, then clear tokens locally. The registration (client id,
    /// identity) and host id are kept for later sign-in. Returns whether revocation was confirmed.
    pub fn logout(&self, client_id: Option<&str>) -> Result<bool> {
        let mut p = self.select(client_id)?;
        let confirmed = match &p.refresh_token {
            Some(rt) => oauth::discover(self.t()).and_then(|d| oauth::revoke(self.t(), &d, &p.client_id, rt)).is_ok(),
            None => false,
        };
        p.access_token = None;
        p.refresh_token = None;
        p.status = "signed_out".into();
        self.store.save(&p)?;
        Ok(confirmed)
    }

    fn plan_token(&self, client_id: Option<&str>) -> Result<String> {
        let p = self.ensure_fresh(client_id)?;
        if !p.sharing() {
            return Err(Error::new(
                "plan_usage_not_enabled",
                "ChatGPT plan usage (chatgpt.tokens.use.direct) was not granted; run login --reconsent",
            ));
        }
        Ok(p.access_token.unwrap_or_default())
    }

    pub fn models(&self, client_id: Option<&str>) -> Result<Vec<responses::Model>> {
        let at = self.plan_token(client_id)?;
        responses::list_models(self.t(), &at)
    }

    /// Stream one Responses request (body from [`responses::request_body`]).
    /// `abort` is polled between stream reads.
    pub fn stream(&self, client_id: Option<&str>, body: &Json, abort: Option<&std::sync::atomic::AtomicBool>, on_event: &mut dyn FnMut(&Json)) -> Result<Json> {
        let at = self.plan_token(client_id)?;
        responses::stream_response(self.t(), &at, body, abort, on_event)
    }
}
