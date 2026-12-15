//! OAuth 2.0 authorization-code + PKCE (public client, no secret) per
//! <https://developers.openai.com/siwc/token-sharing-open-source/sign-in>.

use crate::crypto::{b64url, random_token, sha256};
use crate::error::{Error, Result};
use crate::json::Json;
use crate::transport::{form, parse_query, send, send_json, Request, Transport};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

pub const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
/// Our own name for dynamic registration — never another application's identity.
pub const APP_NAME: &str = "minimal-harness";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const CALLBACK_PATH: &str = "/auth/callback";
/// Example port from the docs; any free loopback port is allowed ("only the port may vary").
pub const PREFERRED_PORT: u16 = 1455;

// ---------------------------------------------------------------- PKCE / attempt

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

pub fn pkce_challenge(verifier: &str) -> String {
    b64url(&sha256(verifier.as_bytes()))
}

impl Pkce {
    pub fn new() -> Result<Pkce> {
        let verifier = random_token().map_err(|e| Error::new("random_unavailable", e))?;
        Ok(Pkce { challenge: pkce_challenge(&verifier), verifier })
    }
}

/// Everything bound to one authorization attempt.
pub struct Attempt {
    pub state: String,
    pub nonce: String,
    pub pkce: Pkce,
    pub redirect_uri: String,
    /// Issued client id when re-authorizing; `None` = new registration via `dynamic_agent_client`.
    pub client_id: Option<String>,
    pub host_id: String,
}

impl Attempt {
    pub fn new(port: u16, client_id: Option<String>, host_id: String) -> Result<Attempt> {
        let r = |_| Error::new("random_unavailable", "OS randomness unavailable");
        Ok(Attempt {
            state: random_token().map_err(r)?,
            nonce: random_token().map_err(r)?,
            pkce: Pkce::new()?,
            redirect_uri: format!("http://127.0.0.1:{}{}", port, CALLBACK_PATH),
            client_id,
            host_id,
        })
    }
}

pub struct Hints<'a> {
    pub id_token_hint: Option<&'a str>,
    pub login_hint: Option<&'a str>,
    /// `prompt=consent` to re-request plan scopes after they were not granted.
    pub reconsent: bool,
}

/// Authorization URL. Contains `id_token_hint` when given — do not log it.
pub fn authorize_url(a: &Attempt, h: &Hints) -> String {
    let mut p: Vec<(&str, &str)> = vec![("client_id", a.client_id.as_deref().unwrap_or(DYNAMIC_CLIENT))];
    if a.client_id.is_none() {
        p.push(("agent_name_hint", APP_NAME));
    }
    p.push(("ext_agent_host_id", &a.host_id));
    if a.client_id.is_some() {
        if let Some(t) = h.id_token_hint {
            p.push(("id_token_hint", t));
        }
        if let Some(e) = h.login_hint {
            p.push(("login_hint", e));
        }
    }
    p.extend_from_slice(&[
        ("response_type", "code"),
        ("redirect_uri", &a.redirect_uri),
        ("scope", SCOPES),
        ("resource", RESOURCE),
        ("state", &a.state),
        ("nonce", &a.nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", &a.pkce.challenge),
    ]);
    if h.reconsent {
        p.push(("prompt", "consent"));
    }
    format!("{}?{}", AUTHORIZE_URL, form(&p))
}

// ---------------------------------------------------------------- callback

#[derive(Debug, PartialEq)]
pub struct Callback {
    pub code: String,
    /// Issued client id to use for the code exchange.
    pub client_id: String,
    pub scope: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum CallbackCheck {
    /// Not for this attempt (wrong/missing state): answer 400 and keep waiting.
    Ignore,
    Done(Result<Callback>),
}

/// Validate callback query parameters against the pending attempt (§3).
pub fn check_callback(query: &str, a: &Attempt) -> CallbackCheck {
    let q = parse_query(query);
    let all = |k: &str| q.iter().filter(|e| e.0 == k).map(|e| e.1.as_str()).collect::<Vec<_>>();
    let states = all("state");
    if states.len() != 1 || !ct_eq(states[0].as_bytes(), a.state.as_bytes()) {
        return CallbackCheck::Ignore;
    }
    if let Some(e) = all("error").first() {
        let desc = all("error_description").first().map(|s| s.to_string()).unwrap_or_default();
        let msg = if *e == "access_denied" { "authorization was denied in the browser".to_string() } else { desc };
        return CallbackCheck::Done(Err(Error::new(e, msg)));
    }
    let incomplete = |m: &str| CallbackCheck::Done(Err(Error::new("registration_incomplete", m)));
    let codes = all("code");
    if codes.len() != 1 || codes[0].is_empty() {
        return incomplete("callback must carry exactly one code");
    }
    let ids = all("client_id");
    if ids.len() > 1 {
        return incomplete("callback carried several client_id values");
    }
    let returned = ids.first().map(|s| s.to_string());
    if let Some(r) = &returned {
        if !crate::store::valid_client_id(r) {
            return incomplete("callback client_id is not a valid issued client id");
        }
    }
    let client_id = match (&a.client_id, returned) {
        (Some(saved), Some(r)) if *saved != r => {
            return CallbackCheck::Done(Err(Error::new(
                "account_mismatch",
                "callback returned a different client id than the selected registration",
            )))
        }
        (Some(saved), _) => saved.clone(),
        (None, Some(r)) => r,
        (None, None) => return incomplete("new registration callback did not include the issued client_id"),
    };
    CallbackCheck::Done(Ok(Callback {
        code: codes[0].to_string(),
        client_id,
        scope: all("scope").first().map(|s| s.to_string()),
    }))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Loopback listener on 127.0.0.1. Bind before opening the browser.
pub struct CallbackServer {
    listener: TcpListener,
    pub port: u16,
}

impl CallbackServer {
    /// Try `preferred` first, then any free port.
    pub fn bind(preferred: u16) -> Result<CallbackServer> {
        let l = TcpListener::bind(("127.0.0.1", preferred))
            .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
            .map_err(|e| Error::new("callback_port_unavailable", e.to_string()))?;
        let port = l.local_addr().map_err(|e| Error::new("callback_port_unavailable", e.to_string()))?.port();
        Ok(CallbackServer { listener: l, port })
    }

    /// Serve requests until a valid callback for `a` arrives or `timeout` elapses.
    pub fn wait(&self, a: &Attempt, timeout: Duration) -> Result<Callback> {
        let deadline = Instant::now() + timeout;
        self.listener.set_nonblocking(true).map_err(|e| Error::new("callback_failed", e.to_string()))?;
        loop {
            if Instant::now() >= deadline {
                return Err(Error::new("cancelled", "timed out waiting for the browser sign-in"));
            }
            let s = match self.listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => return Err(Error::new("callback_failed", e.to_string())),
            };
            if let Some(done) = self.handle(s, a) {
                return done;
            }
        }
    }

    fn handle(&self, s: TcpStream, a: &Attempt) -> Option<Result<Callback>> {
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
        let host_ok = host == format!("127.0.0.1:{}", self.port);
        if method != "GET" || path != CALLBACK_PATH || !host_ok {
            respond(&s, "404 Not Found", "Not found.");
            return None;
        }
        match check_callback(query, a) {
            CallbackCheck::Ignore => {
                respond(&s, "400 Bad Request", "This sign-in link does not match the pending request.");
                None
            }
            CallbackCheck::Done(Ok(c)) => {
                respond(&s, "200 OK", "Signed in to minimal-harness. You can close this tab and return to the terminal.");
                Some(Ok(c))
            }
            CallbackCheck::Done(Err(e)) => {
                respond(&s, "200 OK", "Sign-in did not complete. Return to the terminal for details.");
                Some(Err(e))
            }
        }
    }
}

fn respond(mut s: &TcpStream, status: &str, msg: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>minimal-harness</title><p style=\"font:16px system-ui;margin:3em\">{}</p>",
        msg
    );
    let _ = write!(
        s,
        "HTTP/1.1 {}\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\n\
         content-security-policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = s.flush();
}

/// Open the system browser; returns false when no opener could be started.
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
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| true).unwrap_or(false)
}

// ---------------------------------------------------------------- token endpoint

#[derive(Clone, Debug, PartialEq)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub token_type: String,
    pub expires_in: u64,
    pub scopes: Vec<String>,
    pub earliest_refresh_at: Option<Json>,
}

/// OAuth error body (`{"error": "...", "error_description": "..."}`) → [`Error`].
pub fn oauth_error(status: u16, j: &Json, raw: &str, fallback: &str) -> Error {
    let code = match j.get("error") {
        Some(Json::Str(s)) => s.clone(),
        Some(o) if o.is_obj() => o.str("code").unwrap_or(fallback).to_string(),
        _ => fallback.to_string(),
    };
    let msg = j
        .str("error_description")
        .or_else(|| j.get("error").and_then(|e| e.str("message")))
        .or_else(|| j.str("detail"))
        .map(String::from)
        .unwrap_or_else(|| raw.chars().take(300).collect());
    let mut e = Error::new(&code, msg);
    e.status = Some(status);
    e
}

/// Parse a 200 token response. `prev_scopes` is used when a refresh omits `scope`.
pub fn parse_tokens(j: &Json, prev_scopes: Option<&[String]>) -> Result<Tokens> {
    let bad = |m: &str| Error::new("invalid_token_response", m);
    let scopes: Vec<String> = match (j.str("scope"), prev_scopes) {
        (Some(s), _) => s.split_whitespace().map(String::from).collect(),
        (None, Some(p)) => p.to_vec(),
        (None, None) => return Err(bad("token response has no scope")),
    };
    let access_token = j.str("access_token").filter(|s| !s.is_empty()).ok_or_else(|| bad("missing access_token"))?;
    let token_type = j.str("token_type").unwrap_or("");
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(bad("token_type is not bearer"));
    }
    let expires_in = j.num("expires_in").filter(|n| *n > 0.0).ok_or_else(|| bad("expires_in must be > 0"))? as u64;
    let refresh_token = j.str("refresh_token").filter(|s| !s.is_empty()).map(String::from);
    if refresh_token.is_none() && (scopes.iter().any(|s| s == "offline_access") || prev_scopes.is_some()) {
        return Err(bad("missing refresh_token"));
    }
    let id_token = match j.get("id_token") {
        None | Some(Json::Null) => None,
        Some(Json::Str(s)) if !s.is_empty() => Some(s.clone()),
        _ => return Err(bad("id_token must be a non-empty string")),
    };
    Ok(Tokens {
        access_token: access_token.to_string(),
        refresh_token,
        id_token,
        token_type: token_type.to_string(),
        expires_in,
        scopes,
        earliest_refresh_at: j.get("earliest_refresh_at").filter(|v| **v != Json::Null).cloned(),
    })
}

fn token_post(t: &dyn Transport, body: String) -> Result<(u16, Json, String)> {
    send_json(
        t,
        Request {
            method: "POST",
            url: TOKEN_URL.into(),
            headers: vec![
                ("content-type", "application/x-www-form-urlencoded".into()),
                ("accept", "application/json".into()),
            ],
            body: body.into_bytes(),
        },
    )
}

pub fn exchange_code(t: &dyn Transport, cb: &Callback, a: &Attempt) -> Result<Tokens> {
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &cb.client_id),
        ("code", &cb.code),
        ("code_verifier", &a.pkce.verifier),
        ("redirect_uri", &a.redirect_uri),
        ("resource", RESOURCE),
    ]);
    let (status, j, raw) = token_post(t, body)?;
    if status != 200 {
        return Err(oauth_error(status, &j, &raw, "token_exchange_failed"));
    }
    parse_tokens(&j, None)
}

pub fn refresh(t: &dyn Transport, client_id: &str, refresh_token: &str, prev_scopes: &[String]) -> Result<Tokens> {
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("resource", RESOURCE),
    ]);
    let (status, j, raw) = token_post(t, body)?;
    if status != 200 {
        return Err(oauth_error(status, &j, &raw, "refresh_failed"));
    }
    parse_tokens(&j, Some(prev_scopes))
}

// ---------------------------------------------------------------- discovery / JWKS / revoke

pub struct Discovery {
    pub jwks_uri: String,
    pub revocation_endpoint: Option<String>,
}

fn same_origin(u: &str) -> bool {
    u.strip_prefix(crate::jwt::ISSUER).map_or(false, |r| r.starts_with('/'))
}

pub fn discover(t: &dyn Transport) -> Result<Discovery> {
    let (status, j, _) = send_json(
        t,
        Request { method: "GET", url: DISCOVERY_URL.into(), headers: vec![("accept", "application/json".into())], body: vec![] },
    )?;
    let bad = |m: &str| Error::new("discovery_failed", m);
    if status != 200 || j.str("issuer") != Some(crate::jwt::ISSUER) {
        return Err(bad("unexpected OpenID configuration"));
    }
    let jwks_uri = j.str("jwks_uri").filter(|u| same_origin(u)).ok_or_else(|| bad("jwks_uri missing or off-origin"))?;
    let rev = j.str("revocation_endpoint");
    if rev.map_or(false, |u| !same_origin(u)) {
        return Err(bad("revocation_endpoint off-origin"));
    }
    Ok(Discovery { jwks_uri: jwks_uri.into(), revocation_endpoint: rev.map(String::from) })
}

pub fn fetch_jwks(t: &dyn Transport, d: &Discovery) -> Result<Vec<crate::jwt::Jwk>> {
    let (status, j, _) = send_json(
        t,
        Request { method: "GET", url: d.jwks_uri.clone(), headers: vec![("accept", "application/json".into())], body: vec![] },
    )
    .map_err(|e| Error::new("identity_verification_unavailable", e.message))?;
    if status != 200 {
        return Err(Error::new("identity_verification_unavailable", format!("JWKS HTTP {}", status)));
    }
    crate::jwt::parse_jwks(&j)
}

/// Revoke the renewable session (refresh token). Empty 200 = success, also for invalid tokens.
pub fn revoke(t: &dyn Transport, d: &Discovery, client_id: &str, refresh_token: &str) -> Result<()> {
    let ep = d.revocation_endpoint.as_deref().ok_or_else(|| Error::new("revocation_failed", "no revocation_endpoint"))?;
    let body = form(&[("token", refresh_token), ("token_type_hint", "refresh_token"), ("client_id", client_id)]);
    let mut last = Error::new("revocation_failed", "not attempted");
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300 << attempt));
        }
        let r = send(
            t,
            Request {
                method: "POST",
                url: ep.into(),
                headers: vec![("content-type", "application/x-www-form-urlencoded".into())],
                body: body.clone().into_bytes(),
            },
        );
        match r {
            Ok(resp) if resp.status == 200 => return Ok(()),
            Ok(resp) if resp.status < 500 => {
                let (st, text) = resp.read_text(64 << 10)?;
                let j = Json::parse(&text).unwrap_or(Json::Null);
                return Err(oauth_error(st, &j, &text, "revocation_failed"));
            }
            Ok(resp) => last = Error { status: Some(resp.status), ..Error::new("revocation_failed", "server error") },
            Err(e) => last = e,
        }
    }
    Err(last)
}
