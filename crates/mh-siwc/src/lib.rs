//! ChatGPT / Codex native subscription client for minimal-harness.
//!
//! OAuth sign-in, account storage, locking and token refresh are delegated to
//! [`mh_auth`] (`Provider::Codex`, fixed `client_id = app_EMoamEEZ73f0CkXaXp7hrann`).
//! Inference and model catalog requests go to the Codex subscription backend
//! (`https://chatgpt.com/backend-api/codex` by default).

pub mod cli;
pub mod error;
pub mod provider;
pub mod responses;
#[cfg(test)]
mod tests;

pub use error::{Error, Result};
pub use mh_auth::{net, transport, Account, AccountStatus, CoreTransport, Provider as AuthProvider, Store, Transport};
pub use mh_core::json;

use json::Json;
use std::sync::atomic::AtomicBool;

/// Refresh when the access token has `<= 300` seconds left.
pub const REFRESH_MARGIN: u64 = mh_auth::REFRESH_MARGIN_SECS;

pub fn unix_now() -> u64 {
    mh_auth::unix_now()
}

/// Codex subscription API client backed by [`mh_auth::Store`] and [`Transport`].
pub struct Siwc {
    pub transport: Box<dyn Transport>,
    pub store: Store,
    pub base_url: String,
    pub clock: fn() -> u64,
}

/// Alias for [`Siwc`].
pub type Client = Siwc;

impl Siwc {
    pub fn new(transport: Box<dyn Transport>, store: Store) -> Siwc {
        Siwc {
            transport,
            store,
            base_url: responses::DEFAULT_BASE_URL.into(),
            clock: unix_now,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Siwc {
        self.base_url = base_url.into();
        self
    }

    fn t(&self) -> &dyn Transport {
        &*self.transport
    }

    /// Return the selected Codex account with a usable access token, refreshing on-demand
    /// (serialized across processes via `mh-auth` file lock) when near expiry.
    pub fn ensure_fresh(&self, account: Option<&str>) -> Result<Account> {
        mh_auth::fresh_account_in(&self.store, AuthProvider::Codex, account, self.t(), self.clock).map_err(Error::from)
    }

    /// Force an immediate refresh (ignoring the expiry margin).
    pub fn refresh_now(&self, account: Option<&str>) -> Result<Account> {
        mh_auth::refresh_account_in(&self.store, AuthProvider::Codex, account, self.t(), self.clock).map_err(Error::from)
    }

    /// Fetch the model catalog via `GET {base_url}/models`.
    pub fn models(&self, account: Option<&str>) -> Result<Vec<responses::Model>> {
        let acct = self.ensure_fresh(account)?;
        responses::list_models(self.t(), &self.base_url, &acct.access_token, acct.account_id.as_deref())
    }

    /// Stream one Responses request via `POST {base_url}/responses`.
    /// `abort` is polled between stream reads.
    pub fn stream(
        &self,
        account: Option<&str>,
        body: &Json,
        abort: Option<&AtomicBool>,
        on_event: &mut dyn FnMut(&Json),
    ) -> Result<Json> {
        let acct = self.ensure_fresh(account)?;
        responses::stream_response(
            self.t(),
            &self.base_url,
            &acct.access_token,
            acct.account_id.as_deref(),
            body,
            abort,
            on_event,
        )
    }
}
