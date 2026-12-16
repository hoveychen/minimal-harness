//! OpenAI Codex native subscription OAuth flow:
//! fixed public `client_id`, `localhost:1455` loopback callback (with manual paste fallback),
//! form-urlencoded code exchange, JSON token refresh, and JWT claim extraction.

use crate::crypto::{ct_eq, new_state, Pkce};
use crate::error::{Error, Result};
use crate::jwt::{expiry_from_tokens, parse_claims};
use crate::store::{sanitize_account_id, Account, AccountStatus, Provider};
use crate::transport::{form, parse_query, query_get, send_json, Request, Transport};
use mh_core::json::Json;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const CALLBACK_PORT: u16 = 1455;
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const SCOPES: &str = "openid profile email offline_access api.connectors.read api.connectors.invoke";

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

/// Build the Codex OAuth authorize URL.
pub fn authorize_url(code_challenge: &str, state: &str) -> String {
    let q = form(&[
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPES),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("state", state),
    ]);
    format!("{}?{}", AUTHORIZE_URL, q)
}

/// Parse a pasted callback URL (`http://localhost:1455/auth/callback?code=...&state=...`),
/// bare query string (`code=...&state=...`), or `code#state`.
pub fn parse_pasted_code(pasted: &str) -> Result<(String, Option<String>)> {
    let trimmed = pasted.trim();
    if trimmed.is_empty() {
        return Err(Error::new("invalid_code", "empty authorization code"));
    }

    // 1. Full URL with `?query`
    if let Some((_, after_q)) = trimmed.split_once('?') {
        let query = after_q.split('#').next().unwrap_or(after_q);
        let pairs = parse_query(query);
        if let Some(err) = query_get(&pairs, "error").filter(|s| !s.is_empty()) {
            let desc = query_get(&pairs, "error_description").unwrap_or("");
            return Err(Error::new(err, if desc.is_empty() { err.to_string() } else { desc.to_string() }));
        }
        if let Some(code) = query_get(&pairs, "code").filter(|s| !s.is_empty()) {
            let state = query_get(&pairs, "state").filter(|s| !s.is_empty()).map(String::from);
            return Ok((code.to_string(), state));
        }
    }

    // 2. Bare query string (`code=...&state=...` or `error=...`)
    if trimmed.contains("code=") || trimmed.contains("error=") {
        let pairs = parse_query(trimmed);
        if let Some(err) = query_get(&pairs, "error").filter(|s| !s.is_empty()) {
            let desc = query_get(&pairs, "error_description").unwrap_or("");
            return Err(Error::new(err, if desc.is_empty() { err.to_string() } else { desc.to_string() }));
        }
        if let Some(code) = query_get(&pairs, "code").filter(|s| !s.is_empty()) {
            let state = query_get(&pairs, "state").filter(|s| !s.is_empty()).map(String::from);
            return Ok((code.to_string(), state));
        }
    }

    // 3. `code#state` fallback
    if let Some((code, state)) = trimmed.split_once('#') {
        if !code.is_empty() && !state.is_empty() {
            return Ok((code.to_string(), Some(state.to_string())));
        }
    }

    Err(Error::new(
        "invalid_code",
        "could not find an authorization code — paste the full callback URL, query string, or code#state",
    ))
}

/// Parse pasted callback input and verify `state` if present (or require match when `require_state` is true).
pub fn verify_pasted_code(pasted: &str, expected_state: &str) -> Result<String> {
    let (code, state) = parse_pasted_code(pasted)?;
    if let Some(st) = state {
        if !ct_eq(st.as_bytes(), expected_state.as_bytes()) {
            return Err(Error::new("state_mismatch", "callback state does not match the pending login attempt"));
        }
    }
    Ok(code)
}

// ---------------------------------------------------------------- Localhost callback server

pub struct CallbackServer {
    listener: TcpListener,
    pub port: u16,
}

impl CallbackServer {
    /// Bind `127.0.0.1:1455` for automatic browser callback reception.
    pub fn bind_default() -> Result<CallbackServer> {
        Self::bind_port(CALLBACK_PORT)
    }

    /// Bind `127.0.0.1:<port>` (use `0` in tests for an ephemeral port).
    pub fn bind_port(port: u16) -> Result<CallbackServer> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| Error::new("callback_port_unavailable", format!("bind 127.0.0.1:{}: {}", port, e)))?;
        let actual_port = listener
            .local_addr()
            .map_err(|e| Error::new("callback_port_unavailable", e.to_string()))?
            .port();
        Ok(CallbackServer { listener, port: actual_port })
    }

    /// Wait for a matching `GET /auth/callback?code=...&state=...` until `timeout` elapses.
    pub fn wait(&self, expected_state: &str, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        self.listener
            .set_nonblocking(true)
            .map_err(|e| Error::new("callback_failed", e.to_string()))?;
        loop {
            if Instant::now() >= deadline {
                return Err(Error::new("cancelled", "timed out waiting for the browser callback"));
            }
            let stream = match self.listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => return Err(Error::new("callback_failed", e.to_string())),
            };
            if let Some(res) = self.handle(stream, expected_state) {
                return res;
            }
        }
    }

    fn handle(&self, s: TcpStream, expected_state: &str) -> Option<Result<String>> {
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut r = BufReader::new(&s);
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        let mut host = String::new();
        for _ in 0..100 {
            let mut h = String::new();
            if r.read_line(&mut h).ok()? == 0 || h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.trim().eq_ignore_ascii_case("host") {
                    host = v.trim().to_string();
                }
            }
        }
        let mut it = line.split_whitespace();
        let (method, target) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let host_ok = host == format!("localhost:{}", self.port)
            || host == format!("127.0.0.1:{}", self.port)
            || host == "localhost"
            || host == "127.0.0.1";
        if method != "GET" || path != CALLBACK_PATH || !host_ok {
            respond_html(&s, "404 Not Found", "Not found.");
            return None;
        }
        let pairs = parse_query(query);
        let state = query_get(&pairs, "state").unwrap_or("");
        if !ct_eq(state.as_bytes(), expected_state.as_bytes()) {
            respond_html(&s, "400 Bad Request", "This sign-in link does not match the pending request.");
            return None;
        }
        if let Some(err) = query_get(&pairs, "error").filter(|e| !e.is_empty()) {
            let desc = query_get(&pairs, "error_description").unwrap_or("");
            respond_html(&s, "200 OK", "Sign-in did not complete. Return to the terminal for details.");
            return Some(Err(Error::new(
                err,
                if desc.is_empty() { err.to_string() } else { desc.to_string() },
            )));
        }
        match query_get(&pairs, "code").filter(|c| !c.is_empty()) {
            Some(code) => {
                respond_html(
                    &s,
                    "200 OK",
                    "Signed in to minimal-harness. You can close this tab and return to the terminal.",
                );
                Some(Ok(code.to_string()))
            }
            None => {
                respond_html(&s, "400 Bad Request", "Missing authorization code.");
                Some(Err(Error::new("invalid_code", "callback did not include an authorization code")))
            }
        }
    }
}

fn respond_html(mut s: &TcpStream, status: &str, msg: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>minimal-harness</title><p style=\"font:16px system-ui;margin:3em\">{}</p>",
        msg
    );
    let _ = write!(
        s,
        "HTTP/1.1 {}\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = s.flush();
}

// ---------------------------------------------------------------- Token exchange & refresh

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_in: u64,
}

/// Exchange an authorization code + PKCE verifier for tokens (`application/x-www-form-urlencoded`).
pub fn exchange_code(t: &dyn Transport, verifier: &str, code: &str) -> Result<TokenResponse> {
    if verifier.is_empty() || code.is_empty() {
        return Err(Error::new("invalid_request", "missing code or PKCE verifier"));
    }
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", REDIRECT_URI),
        ("client_id", CLIENT_ID),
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
    if !(200..300).contains(&status) {
        let code = j.str("error").unwrap_or("token_exchange_failed");
        let desc = j
            .str("error_description")
            .map(String::from)
            .unwrap_or_else(|| format!("Codex token exchange failed: {}", raw.trim().chars().take(300).collect::<String>()));
        return Err(Error::with_status(code, desc, status));
    }
    let access_token = j
        .str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("invalid_token_response", "Codex token exchange missing access_token"))?
        .to_string();
    let refresh_token = j
        .str("refresh_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("invalid_token_response", "Codex token exchange missing refresh_token"))?
        .to_string();
    let id_token = j.str("id_token").filter(|s| !s.is_empty()).map(String::from);
    let expires_in = j.num("expires_in").filter(|n| *n > 0.0).map(|n| n as u64).unwrap_or(0);
    Ok(TokenResponse { access_token, refresh_token: Some(refresh_token), id_token, expires_in })
}

/// Refresh a Codex access token (`application/json`).
/// Returns a permanent error (`err.is_permanent() == true`) on HTTP 401 or when the response
/// body contains `"refresh_token_"`.
pub fn refresh_token(t: &dyn Transport, rt: &str) -> Result<TokenResponse> {
    if rt.is_empty() {
        return Err(Error::permanent("invalid_grant", "missing refresh_token", None));
    }
    let body = Json::obj()
        .with("client_id", CLIENT_ID)
        .with("grant_type", "refresh_token")
        .with("refresh_token", rt);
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
    if !(200..300).contains(&status) {
        let code = j
            .str("error")
            .or_else(|| j.get("error").and_then(|e| e.str("code")))
            .unwrap_or("refresh_failed");
        let msg = format!(
            "Codex token refresh failed: {}",
            j.str("error_description")
                .or_else(|| j.get("error").and_then(|e| e.str("message")))
                .unwrap_or_else(|| raw.trim())
                .chars()
                .take(300)
                .collect::<String>()
        );
        if status == 401 || raw.contains("refresh_token_") {
            let perm_code = if code == "refresh_failed" { "refresh_token_invalidated" } else { code };
            return Err(Error::permanent(perm_code, msg, Some(status)));
        }
        return Err(Error::with_status(code, msg, status));
    }
    let access_token = j
        .str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new("invalid_token_response", "Codex token refresh missing access_token"))?
        .to_string();
    let refresh_token = j.str("refresh_token").filter(|s| !s.is_empty()).map(String::from);
    let id_token = j.str("id_token").filter(|s| !s.is_empty()).map(String::from);
    let expires_in = j.num("expires_in").filter(|n| *n > 0.0).map(|n| n as u64).unwrap_or(0);
    Ok(TokenResponse { access_token, refresh_token, id_token, expires_in })
}

/// Convert ChatGPT internal plan enum to a user-facing label (matches foxy-switcher `PlanLabel`).
pub fn plan_label(raw: &str) -> String {
    match raw {
        "" | "unknown" => "Codex".into(),
        "free" => "Codex Free".into(),
        "go" => "Codex Go".into(),
        "plus" => "Codex Plus".into(),
        "pro" => "Codex Pro".into(),
        "prolite" => "Codex Pro Lite".into(),
        "team" => "Codex Team".into(),
        "self_serve_business_prolite" => "Codex Business Premium".into(),
        "self_serve_business_usage_based" => "Codex Business Usage-Based".into(),
        "business" => "Codex Business".into(),
        "ent26" | "enterprise" => "Codex Enterprise".into(),
        "enterprise_cbp_automation" => "Codex Enterprise Automation".into(),
        "enterprise_cbp_usage_based" => "Codex Enterprise Usage-Based".into(),
        "edu" => "Codex Edu".into(),
        "edu_plus" => "Codex Edu Plus".into(),
        "edu_pro" => "Codex Edu Pro".into(),
        other => {
            let words: Vec<String> = other
                .split(|c| c == '_' || c == '-')
                .filter(|w| !w.is_empty())
                .map(|w| {
                    let mut chars = w.chars();
                    match chars.next() {
                        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                        None => String::new(),
                    }
                })
                .collect();
            if words.is_empty() {
                "Codex".into()
            } else {
                format!("Codex {}", words.join(" "))
            }
        }
    }
}

/// Complete a Codex login from an authorization code + PKCE verifier.
pub fn complete_login(t: &dyn Transport, verifier: &str, code: &str, now: u64) -> Result<Account> {
    let tok = exchange_code(t, verifier, code)?;
    let claims = tok
        .id_token
        .as_deref()
        .and_then(|id| parse_claims(id).ok())
        .or_else(|| parse_claims(&tok.access_token).ok());

    let (email, name, sub, account_id, user_id, plan_raw) = match claims {
        Some(c) => {
            let (aid, plan_t, uid) = match c.openai_auth {
                Some(oa) => (oa.chatgpt_account_id, oa.chatgpt_plan_type, oa.chatgpt_user_id),
                None => (None, None, None),
            };
            (c.email, c.name, c.sub, aid, uid, plan_t)
        }
        None => (None, None, None, None, None, None),
    };

    let raw_id = user_id
        .as_deref()
        .or(sub.as_deref())
        .or(account_id.as_deref())
        .or(email.as_deref())
        .unwrap_or("codex");
    let id = sanitize_account_id(raw_id);

    let id_tok_ref = tok.id_token.as_deref().unwrap_or("");
    let expires_at = expiry_from_tokens(&[&tok.access_token, id_tok_ref])
        .or_else(|| if tok.expires_in > 0 { Some(now.saturating_add(tok.expires_in)) } else { None })
        .unwrap_or(0);

    Ok(Account {
        id,
        provider: Provider::Codex,
        email,
        name,
        account_id,
        plan: Some(plan_label(plan_raw.as_deref().unwrap_or(""))),
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        id_token: tok.id_token,
        expires_at,
        scopes: SCOPES.split_whitespace().map(String::from).collect(),
        status: AccountStatus::Active,
        saved_at: now,
    })
}

/// Refresh a stored Codex account in place.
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
        if let Ok(c) = parse_claims(&new_idt) {
            if c.email.is_some() {
                acct.email = c.email;
            }
            if c.name.is_some() {
                acct.name = c.name;
            }
            if let Some(oa) = c.openai_auth {
                if oa.chatgpt_account_id.is_some() {
                    acct.account_id = oa.chatgpt_account_id;
                }
                if let Some(pt) = oa.chatgpt_plan_type {
                    acct.plan = Some(plan_label(&pt));
                }
            }
        }
        acct.id_token = Some(new_idt);
    }
    let id_tok_ref = acct.id_token.as_deref().unwrap_or("");
    if let Some(exp) = expiry_from_tokens(&[&acct.access_token, id_tok_ref]) {
        acct.expires_at = exp;
    } else if tok.expires_in > 0 {
        acct.expires_at = now.saturating_add(tok.expires_in);
    }
    acct.status = AccountStatus::Active;
    acct.saved_at = now;
    Ok(())
}
