//! Google Antigravity (AGY) subscription OAuth flow:
//! installed-app `client_id` + `client_secret`, 9 Google scopes, `access_type=offline`,
//! `prompt=consent`, manual paste (bare code / callback URL / query), form-urlencoded
//! exchange & refresh (non-rotating refresh_token), and email via `id_token` or `/v1/userinfo`.

use crate::crypto::{ct_eq, new_state, Pkce};
use crate::error::{Error, Result};
use crate::jwt::parse_claims;
use crate::store::{sanitize_account_id, Account, AccountStatus, Provider};
use crate::transport::{form, parse_query, query_get, send_json, Request, Transport};
use mh_core::json::Json;

pub const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
pub const CLIENT_SECRET: &str = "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";
pub const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

pub const SCOPES: &str = concat!(
    "openid ",
    "email ",
    "profile ",
    "https://www.googleapis.com/auth/cloud-platform ",
    "https://www.googleapis.com/auth/userinfo.email ",
    "https://www.googleapis.com/auth/userinfo.profile ",
    "https://www.googleapis.com/auth/cclog ",
    "https://www.googleapis.com/auth/experimentsandconfigs ",
    "https://www.googleapis.com/auth/aicode"
);

#[derive(Clone, Debug)]
pub struct Attempt {
    pub pkce: Pkce,
    pub state: String,
}

impl Attempt {
    pub fn new() -> Result<Attempt> {
        Ok(Attempt { pkce: Pkce::new()?, state: new_state()? })
    }

    pub fn authorize_url(&self) -> String {
        authorize_url(&self.pkce.challenge, &self.state)
    }
}

/// Build the Google OAuth authorize URL for Antigravity.
pub fn authorize_url(code_challenge: &str, state: &str) -> String {
    let q = form(&[
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("response_type", "code"),
        ("scope", SCOPES),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
    ]);
    format!("{}?{}", AUTHORIZE_URL, q)
}

/// Parse pasted input from the Antigravity callback page:
/// a bare code (`4/0A...`), full callback URL, or `code=...&state=...` query string.
pub fn parse_pasted_code(pasted: &str) -> Result<(String, Option<String>)> {
    let trimmed = pasted.trim();
    if trimmed.is_empty() {
        return Err(Error::new("invalid_code", "empty authorization code"));
    }
    if trimmed.contains("code=") || trimmed.contains("error=") {
        let raw_query = match trimmed.split_once('?') {
            Some((_, q)) => q.split('#').next().unwrap_or(q),
            None => trimmed,
        };
        let pairs = parse_query(raw_query);
        if let Some(err) = query_get(&pairs, "error").filter(|s| !s.is_empty()) {
            return Err(Error::new(err, format!("Google returned an error: {}", err)));
        }
        if let Some(code) = query_get(&pairs, "code").filter(|s| !s.is_empty()) {
            let state = query_get(&pairs, "state").filter(|s| !s.is_empty()).map(String::from);
            return Ok((code.to_string(), state));
        }
        return Err(Error::new("invalid_code", "could not find an authorization code in the pasted text"));
    }
    if trimmed.contains(|c: char| c.is_whitespace() || c == '?' || c == '&') || trimmed.starts_with("http") {
        return Err(Error::new(
            "invalid_code",
            "could not find an authorization code — paste the code shown on the Antigravity page",
        ));
    }
    Ok((trimmed.to_string(), None))
}

/// Parse pasted input and verify `state` when present.
pub fn verify_pasted_code(pasted: &str, expected_state: &str) -> Result<String> {
    let (code, state) = parse_pasted_code(pasted)?;
    if let Some(st) = state {
        if !ct_eq(st.as_bytes(), expected_state.as_bytes()) {
            return Err(Error::new("state_mismatch", "pasted state does not match the pending login attempt"));
        }
    }
    Ok(code)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_in: u64,
    pub scopes: Vec<String>,
}

fn classify_google_error(status: u16, j: &Json, raw: &str, fallback_code: &str) -> Error {
    let code = j.str("error").unwrap_or(fallback_code);
    let desc = match (j.str("error"), j.str("error_description")) {
        (Some(e), Some(d)) if !d.is_empty() => format!("{}: {}", e, d),
        (Some(e), _) => e.to_string(),
        _ => raw.trim().chars().take(300).collect(),
    };
    if code == "invalid_grant" {
        return Error::permanent("invalid_grant", desc, Some(status));
    }
    Error::with_status(code, desc, status)
}

/// Exchange an authorization code + PKCE verifier for Google OAuth tokens (`application/x-www-form-urlencoded`).
pub fn exchange_code(t: &dyn Transport, verifier: &str, code: &str) -> Result<TokenResponse> {
    if verifier.is_empty() || code.is_empty() {
        return Err(Error::new("invalid_request", "missing code or PKCE verifier"));
    }
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", REDIRECT_URI),
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("code_verifier", verifier),
    ]);
    let (status, j, raw) = send_json(
        t,
        Request {
            method: "POST",
            url: TOKEN_URL.into(),
            headers: vec![
                ("content-type".into(), "application/x-www-form-urlencoded".into()),
                ("accept".into(), "application/json".into()),
            ],
            body: body.into_bytes(),
        },
    )?;
    if status != 200 {
        return Err(classify_google_error(status, &j, &raw, "token_exchange_failed"));
    }
    let access_token = j
        .str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("invalid_token_response", "agy code exchange: response has no access_token"))?
        .to_string();
    let refresh_token = j
        .str("refresh_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::new(
                "invalid_token_response",
                "agy code exchange: response has no refresh_token (revoke the app grant in your Google account and try again)",
            )
        })?
        .to_string();
    let id_token = j.str("id_token").filter(|s| !s.is_empty()).map(String::from);
    let token_type = j.str("token_type").filter(|s| !s.is_empty()).map(String::from);
    let expires_in = j.num("expires_in").filter(|n| *n > 0.0).map(|n| n as u64).unwrap_or(3599);
    let scopes = j
        .str("scope")
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    Ok(TokenResponse { access_token, refresh_token: Some(refresh_token), id_token, token_type, expires_in, scopes })
}

/// Refresh a Google OAuth access token (`application/x-www-form-urlencoded`).
/// Google does not rotate this client's refresh token; callers preserve the existing one.
/// Returns a permanent error (`err.is_permanent() == true`) on `invalid_grant`.
pub fn refresh_token(t: &dyn Transport, rt: &str) -> Result<TokenResponse> {
    if rt.is_empty() {
        return Err(Error::permanent("invalid_grant", "missing refresh_token", None));
    }
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", rt),
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
    ]);
    let (status, j, raw) = send_json(
        t,
        Request {
            method: "POST",
            url: TOKEN_URL.into(),
            headers: vec![
                ("content-type".into(), "application/x-www-form-urlencoded".into()),
                ("accept".into(), "application/json".into()),
            ],
            body: body.into_bytes(),
        },
    )?;
    if status != 200 {
        return Err(classify_google_error(status, &j, &raw, "refresh_failed"));
    }
    let access_token = j
        .str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("invalid_token_response", "agy token refresh: response has no access_token"))?
        .to_string();
    let refresh_token = j.str("refresh_token").filter(|s| !s.is_empty()).map(String::from);
    let id_token = j.str("id_token").filter(|s| !s.is_empty()).map(String::from);
    let token_type = j.str("token_type").filter(|s| !s.is_empty()).map(String::from);
    let expires_in = j.num("expires_in").filter(|n| *n > 0.0).map(|n| n as u64).unwrap_or(3599);
    let scopes = j
        .str("scope")
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    Ok(TokenResponse { access_token, refresh_token, id_token, token_type, expires_in, scopes })
}

/// Fetch `(email, name)` from `GET https://openidconnect.googleapis.com/v1/userinfo`.
pub fn fetch_userinfo(t: &dyn Transport, access_token: &str) -> Result<(String, Option<String>)> {
    let (status, j, raw) = send_json(
        t,
        Request {
            method: "GET",
            url: USERINFO_URL.into(),
            headers: vec![
                ("authorization".into(), format!("Bearer {}", access_token)),
                ("accept".into(), "application/json".into()),
            ],
            body: Vec::new(),
        },
    )?;
    if status != 200 {
        return Err(Error::with_status(
            "userinfo_failed",
            format!("agy userinfo failed: {}", raw.trim().chars().take(300).collect::<String>()),
            status,
        ));
    }
    let email = j
        .str("email")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("userinfo_failed", "agy login: Google did not return an email"))?
        .to_string();
    let name = j.str("name").map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    Ok((email, name))
}

/// Complete an AGY login from pasted code / URL: exchange code, resolve email from `id_token`
/// or fallback to `/v1/userinfo`, and build a persisted `Account`.
pub fn complete_login(t: &dyn Transport, attempt: &Attempt, pasted: &str, now: u64) -> Result<Account> {
    let code = verify_pasted_code(pasted, &attempt.state)?;
    let tok = exchange_code(t, &attempt.pkce.verifier, &code)?;

    let (mut email, mut name) = tok
        .id_token
        .as_deref()
        .and_then(|idt| parse_claims(idt).ok())
        .map(|c| (c.email, c.name))
        .unwrap_or((None, None));

    if email.is_none() {
        let (ui_email, ui_name) = fetch_userinfo(t, &tok.access_token)?;
        email = Some(ui_email);
        if name.is_none() {
            name = ui_name;
        }
    }

    let email_str = email.unwrap_or_default();
    let id = sanitize_account_id(&email_str.to_ascii_lowercase());
    let scopes = if tok.scopes.is_empty() {
        SCOPES.split_whitespace().map(String::from).collect()
    } else {
        tok.scopes
    };

    Ok(Account {
        id,
        provider: Provider::Agy,
        email: Some(email_str),
        name,
        account_id: None,
        plan: Some("Antigravity".into()),
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        id_token: tok.id_token,
        expires_at: now.saturating_add(tok.expires_in),
        scopes,
        status: AccountStatus::Active,
        saved_at: now,
    })
}

/// Refresh a stored AGY account in place (preserving the old `refresh_token` unless Google returns a new one).
pub fn refresh_account(t: &dyn Transport, acct: &mut Account, now: u64) -> Result<()> {
    let rt = acct
        .refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::permanent("invalid_grant", "no refresh_token stored; run login again", None))?;
    let tok = refresh_token(t, rt)?;
    acct.access_token = tok.access_token;
    if let Some(new_rt) = tok.refresh_token {
        acct.refresh_token = Some(new_rt);
    }
    if let Some(new_idt) = tok.id_token {
        acct.id_token = Some(new_idt);
    }
    if !tok.scopes.is_empty() {
        acct.scopes = tok.scopes;
    }
    acct.expires_at = now.saturating_add(tok.expires_in);
    acct.status = AccountStatus::Active;
    acct.saved_at = now;
    Ok(())
}
