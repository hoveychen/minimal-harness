//! Anthropic Claude subscription OAuth flow (PKCE S256, manual paste `code#state`,
//! JSON token exchange & refresh with refresh_token rotation, `/api/oauth/profile`).

use crate::crypto::{ct_eq, new_state, Pkce};
use crate::error::{Error, Result};
use crate::store::{sanitize_account_id, Account, AccountStatus, Provider};
use crate::transport::{form, send_json, Request, Transport};
use mh_core::json::Json;

pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
pub const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
pub const ANTHROPIC_BETA: &str = "oauth-2025-04-20";
pub const SCOPES: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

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

/// Build the Claude OAuth authorize URL.
pub fn authorize_url(code_challenge: &str, state: &str) -> String {
    let q = form(&[
        ("client_id", CLIENT_ID),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("scope", SCOPES),
        ("redirect_uri", REDIRECT_URI),
        ("state", state),
        ("response_type", "code"),
    ]);
    format!("{}?{}", AUTHORIZE_URL, q)
}

/// Parse the `code#state` string pasted from `platform.claude.com/oauth/code/callback`.
pub fn parse_pasted_code(pasted: &str) -> Result<(String, String)> {
    let trimmed = pasted.trim();
    if trimmed.is_empty() {
        return Err(Error::new("invalid_code", "empty authorization code"));
    }
    let Some((code, state)) = trimmed.split_once('#') else {
        return Err(Error::new("invalid_code", "invalid code format — expected 'authorizationCode#state'"));
    };
    if code.is_empty() || state.is_empty() {
        return Err(Error::new("invalid_code", "invalid code format — expected 'authorizationCode#state'"));
    }
    Ok((code.to_string(), state.to_string()))
}

/// Parse `code#state` and verify `state` matches `expected_state` in constant time.
pub fn verify_pasted_code(pasted: &str, expected_state: &str) -> Result<(String, String)> {
    let (code, state) = parse_pasted_code(pasted)?;
    if !ct_eq(state.as_bytes(), expected_state.as_bytes()) {
        return Err(Error::new("state_mismatch", "pasted state does not match the pending login attempt"));
    }
    Ok((code, state))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub token_type: Option<String>,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub account_uuid: String,
    pub email: Option<String>,
    pub full_name: Option<String>,
    pub organization_name: Option<String>,
    pub plan: String,
    pub subscription_type: String,
    pub rate_limit_tier: Option<String>,
}

pub fn derive_plan(sub_type: &str, rate_tier: Option<&str>) -> String {
    match sub_type {
        "max" => match rate_tier {
            Some("default_claude_max_20x") => "Claude Max 20x".into(),
            Some("default_claude_max_5x") => "Claude Max 5x".into(),
            _ => "Claude Max".into(),
        },
        "pro" => "Claude Pro".into(),
        "team_premium" => "Claude Team Premium".into(),
        "team" => "Claude Team".into(),
        "free" => "API / Free".into(),
        _ => String::new(),
    }
}

fn classify_token_error(status: u16, j: &Json, raw: &str) -> Error {
    let code = j.str("error").unwrap_or("token_error");
    let desc = j
        .str("error_description")
        .or_else(|| j.get("error").and_then(|e| e.str("message")))
        .map(String::from)
        .unwrap_or_else(|| raw.trim().chars().take(300).collect());
    if code == "invalid_grant" {
        return Error::permanent("invalid_grant", desc, Some(status));
    }
    Error::with_status(code, desc, status)
}

fn post_token(t: &dyn Transport, body: Json) -> Result<TokenResponse> {
    let (status, j, raw) = send_json(
        t,
        Request {
            method: "POST",
            url: TOKEN_URL.into(),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("accept".into(), "application/json".into()),
            ],
            body: body.to_string().into_bytes(),
        },
    )?;
    if status != 200 {
        return Err(classify_token_error(status, &j, &raw));
    }
    let access_token = j
        .str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("invalid_token_response", "empty access_token in Claude token response"))?
        .to_string();
    let refresh_token = j.str("refresh_token").filter(|s| !s.is_empty()).map(String::from);
    let expires_in = j.num("expires_in").filter(|n| *n > 0.0).map(|n| n as u64).unwrap_or(0);
    let token_type = j.str("token_type").filter(|s| !s.is_empty()).map(String::from);
    let scopes = j
        .str("scope")
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    Ok(TokenResponse { access_token, refresh_token, expires_in, token_type, scopes })
}

/// Exchange an authorization code + PKCE verifier for tokens (JSON body).
pub fn exchange_code(t: &dyn Transport, verifier: &str, code: &str, state: &str) -> Result<TokenResponse> {
    let body = Json::obj()
        .with("grant_type", "authorization_code")
        .with("code", code)
        .with("code_verifier", verifier)
        .with("client_id", CLIENT_ID)
        .with("redirect_uri", REDIRECT_URI)
        .with("state", state);
    post_token(t, body)
}

/// Refresh an access token using a refresh token (JSON body).
/// Returns a permanent error (`err.is_permanent() == true`) when Anthropic replies `invalid_grant`.
pub fn refresh_token(t: &dyn Transport, rt: &str) -> Result<TokenResponse> {
    if rt.is_empty() {
        return Err(Error::permanent("invalid_grant", "missing refresh_token", None));
    }
    let body = Json::obj()
        .with("grant_type", "refresh_token")
        .with("refresh_token", rt)
        .with("client_id", CLIENT_ID);
    post_token(t, body)
}

/// Fetch account owner & subscription metadata from `GET /api/oauth/profile`.
pub fn fetch_profile(t: &dyn Transport, access_token: &str) -> Result<Profile> {
    let (status, j, raw) = send_json(
        t,
        Request {
            method: "GET",
            url: PROFILE_URL.into(),
            headers: vec![
                ("authorization".into(), format!("Bearer {}", access_token)),
                ("anthropic-beta".into(), ANTHROPIC_BETA.into()),
                ("accept".into(), "application/json".into()),
            ],
            body: Vec::new(),
        },
    )?;
    if status == 429 {
        return Err(Error::with_status("rate_limited", format!("profile rate limited: {}", raw.trim()), 429));
    }
    if status == 403 && j.get("error").and_then(|e| e.str("type")) == Some("permission_error") {
        return Err(Error::with_status(
            "org_disabled",
            format!("OAuth disabled for organization: {}", raw.trim()),
            403,
        ));
    }
    if status != 200 {
        return Err(Error::with_status(
            "profile_failed",
            format!("Claude profile request failed: {}", raw.trim().chars().take(300).collect::<String>()),
            status,
        ));
    }
    let acct = j.get("account");
    let org = j.get("organization");
    let has_max = acct.and_then(|a| a.get("has_claude_max")).and_then(|v| v.as_bool()).unwrap_or(false);
    let has_pro = acct.and_then(|a| a.get("has_claude_pro")).and_then(|v| v.as_bool()).unwrap_or(false);
    let org_type = org.and_then(|o| o.str("organization_type")).unwrap_or("");
    let rate_tier = org.and_then(|o| o.str("rate_limit_tier")).filter(|s| !s.is_empty());

    let sub_type = if has_max {
        "max"
    } else if has_pro {
        "pro"
    } else if org_type == "claude_team" {
        if rate_tier.map_or(false, |r| r.contains("claude_max")) {
            "team_premium"
        } else {
            "team"
        }
    } else {
        "free"
    };
    let plan = derive_plan(sub_type, rate_tier);
    Ok(Profile {
        account_uuid: acct.and_then(|a| a.str("uuid")).unwrap_or("").to_string(),
        email: acct.and_then(|a| a.str("email")).filter(|s| !s.is_empty()).map(String::from),
        full_name: acct.and_then(|a| a.str("full_name")).filter(|s| !s.is_empty()).map(String::from),
        organization_name: org.and_then(|o| o.str("name")).filter(|s| !s.is_empty()).map(String::from),
        plan,
        subscription_type: sub_type.to_string(),
        rate_limit_tier: rate_tier.map(String::from),
    })
}

/// Complete a Claude login from pasted `code#state`: verify state, exchange code, fetch profile.
pub fn complete_login(t: &dyn Transport, attempt: &Attempt, pasted: &str, now: u64) -> Result<Account> {
    let (code, state) = verify_pasted_code(pasted, &attempt.state)?;
    let tok = exchange_code(t, &attempt.pkce.verifier, &code, &state)?;
    let prof = fetch_profile(t, &tok.access_token)?;

    let raw_id = if !prof.account_uuid.is_empty() {
        prof.account_uuid.as_str()
    } else if let Some(email) = prof.email.as_deref() {
        email
    } else {
        "claude"
    };
    let id = sanitize_account_id(raw_id);
    let account_id = if prof.account_uuid.is_empty() { None } else { Some(prof.account_uuid) };
    let expires_at = if tok.expires_in > 0 { now.saturating_add(tok.expires_in) } else { 0 };
    let scopes = if tok.scopes.is_empty() {
        SCOPES.split_whitespace().map(String::from).collect()
    } else {
        tok.scopes
    };

    Ok(Account {
        id,
        provider: Provider::Claude,
        email: prof.email,
        name: prof.full_name,
        account_id,
        plan: if prof.plan.is_empty() { None } else { Some(prof.plan) },
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        id_token: None,
        expires_at,
        scopes,
        status: AccountStatus::Active,
        saved_at: now,
    })
}

/// Refresh a stored Claude account in place (overwriting rotating `refresh_token` when returned).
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
    if tok.expires_in > 0 {
        acct.expires_at = now.saturating_add(tok.expires_in);
    }
    if !tok.scopes.is_empty() {
        acct.scopes = tok.scopes;
    }
    acct.status = AccountStatus::Active;
    acct.saved_at = now;
    Ok(())
}
