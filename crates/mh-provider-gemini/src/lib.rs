//! Gemini provider: the native `generateContent` / `streamGenerateContent?alt=sse` protocol.
//!
//! Wire shapes follow what gemini-cli (google-gemini/gemini-cli @ a637190, via `@google/genai`
//! 1.30.0) actually sends — captured from a real run against a mock server, see
//! `tests/fixtures/`. Key order inside every object is the SDK's, so bodies are byte-comparable.
//!
//! - [`wire`]: request bodies (`contents`, `systemInstruction`, `tools`, `generationConfig`);
//! - [`stream`]: SSE parsing into [`mh_core::msg::Reply`] + streamed [`mh_core::provider::Ev`]s,
//!   with gemini-cli's stream validation (`InvalidStreamError` cases);
//! - [`Client`]: the [`mh_core::provider::Provider`] — endpoint, auth, retries;
//! - [`Transport`]: the HTTP seam (default: `mh_core::http`), injectable for tests.

pub mod stream;
pub mod wire;

use mh_core::http;
use mh_core::json::Json;
use mh_core::msg::{Reply, ABORTED};
use mh_core::provider::{Ev, Provider, Purpose, Req};
use mh_core::util::sleep_unless_aborted;
use std::fmt;
use std::io::Read;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const CLOUDCODE_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const CLOUDCODE_PROJECT: &str = "aicode-consumers";
pub const API_VERSION: &str = "v1beta";

/// Default User-Agent for Cloud Code / Antigravity subscription OAuth.
/// Must contain `antigravity` or the server rejects with 403 `SUBSCRIPTION_REQUIRED`.
pub fn default_antigravity_user_agent() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    format!(
        "antigravity/cli/1.5.12 (aidev_client; os_type={}; arch={}; cl=1024904911; auth_method=consumer)",
        os, arch
    )
}

/// Configuration for Google AI Ultra / Pro subscription OAuth (Cloud Code / Antigravity).
#[derive(Clone)]
pub struct SubscriptionOAuth {
    /// Optional account selector (id / email / account_id); `None` uses the active account.
    pub account: Option<String>,
    /// Cloud Code project id sent in the request envelope (default `"aicode-consumers"`).
    pub project: String,
    /// Optional custom credential store (default `mh_auth::Store::for_provider(Provider::Agy)`).
    pub store: Option<mh_auth::Store>,
    /// Optional custom OAuth refresh transport (default `mh_auth::CoreTransport::from_env`).
    pub auth_transport: Option<Arc<dyn mh_auth::Transport>>,
    /// Optional forward proxy for OAuth token refresh when `auth_transport` is `None`.
    pub proxy: Option<String>,
    /// Optional clock for deterministic token expiry checks in tests (default `mh_auth::unix_now`).
    pub clock: Option<fn() -> u64>,
}

impl Default for SubscriptionOAuth {
    fn default() -> Self {
        SubscriptionOAuth {
            account: None,
            project: CLOUDCODE_PROJECT.to_string(),
            store: None,
            auth_transport: None,
            proxy: None,
            clock: None,
        }
    }
}

impl SubscriptionOAuth {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_account(mut self, account: Option<String>) -> Self {
        self.account = account;
        self
    }

    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.project = project.into();
        self
    }

    pub fn with_store(mut self, store: mh_auth::Store) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_transport(mut self, transport: Arc<dyn mh_auth::Transport>) -> Self {
        self.auth_transport = Some(transport);
        self
    }

    pub fn with_proxy(mut self, proxy: Option<String>) -> Self {
        self.proxy = proxy;
        self
    }

    pub fn with_clock(mut self, clock: fn() -> u64) -> Self {
        self.clock = Some(clock);
        self
    }
}

impl fmt::Debug for SubscriptionOAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionOAuth")
            .field("account", &self.account)
            .field("project", &self.project)
            .field("store", &self.store)
            .field("auth_transport", &self.auth_transport.as_ref().map(|_| "<custom>"))
            .field("proxy", &self.proxy)
            .finish()
    }
}

/// How requests are authenticated.
#[derive(Clone, Debug)]
pub enum Auth {
    /// Google AI Studio API key, sent as `x-goog-api-key` (what gemini-cli does for `gemini-api-key`).
    ApiKey(String),
    /// Vertex AI (project/location + ADC token). Interface only: not implemented.
    Vertex { project: String, location: String },
    /// Google AI Ultra / Pro subscription OAuth with default store, active account, and `"aicode-consumers"` project.
    SubscriptionOAuth,
    /// Google AI Ultra / Pro subscription OAuth with explicit configuration.
    SubscriptionOAuthWith(SubscriptionOAuth),
}

impl Auth {
    pub fn is_subscription(&self) -> bool {
        matches!(self, Auth::SubscriptionOAuth | Auth::SubscriptionOAuthWith(_))
    }

    fn subscription_cfg(&self) -> Option<SubscriptionOAuth> {
        match self {
            Auth::SubscriptionOAuth => Some(SubscriptionOAuth::default()),
            Auth::SubscriptionOAuthWith(cfg) => Some(cfg.clone()),
            _ => None,
        }
    }
}

/// One HTTP response: status, `Retry-After` (if any) and the body stream.
pub struct HttpResp {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Box<dyn Read + Send>,
}

/// The HTTP seam. `post` sends a JSON body and returns the response head and body stream;
/// `get` the same for a GET.
pub trait Transport: Send + Sync {
    fn post(&self, url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<HttpResp, String>;
    fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResp, String>;
}

/// The default transport: `mh_core::http` (plain HTTP; https through a proxy or the `tls` feature).
pub struct HttpTransport {
    pub proxy: Option<String>,
    pub timeout: Duration,
}

impl HttpTransport {
    fn send(&self, method: &str, url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<HttpResp, String> {
        let req = http::Request { method, url, headers: headers.to_vec(), body, proxy: self.proxy.as_deref(), timeout: self.timeout };
        let r = http::send(&req)?;
        let retry_after = r.header("retry-after").map(|s| s.to_string());
        Ok(HttpResp { status: r.status, retry_after, body: Box::new(r.body) })
    }
}

impl Transport for HttpTransport {
    fn post(&self, url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<HttpResp, String> {
        self.send("POST", url, headers, body)
    }
    fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResp, String> {
        self.send("GET", url, headers, &[])
    }
}

/// gemini-cli `retryWithBackoff` (utils/retry.ts): 10 attempts, 5 s doubling to 30 s, ±30 % jitter;
/// a server-given `RetryInfo.retryDelay` in the error body raises the delay (`Retry-After` is ignored, as upstream).
pub const CONNECT_MAX_ATTEMPTS: u32 = 10;
const CONNECT_INITIAL_MS: u64 = 5000;
const CONNECT_MAX_MS: u64 = 30000;
/// geminiChat.ts `MID_STREAM_RETRY_OPTIONS`: a stream that broke or failed validation is retried
/// up to 4 attempts in total, 1 s doubling.
pub const STREAM_MAX_ATTEMPTS: u32 = 4;
const STREAM_INITIAL_MS: u64 = 1000;

pub struct Client {
    pub base_url: String,
    pub auth: Auth,
    pub model: String,
    pub user_agent: String,
    pub cfg: wire::GenCfg,
    pub transport: Box<dyn Transport>,
    /// Append every request body to this file (debugging / fixtures).
    pub dump: Option<String>,
    /// Scale for retry delays (tests set 0).
    pub delay_scale: f64,
    /// A harness with its own body shape (agy-like: per-tool declaration objects, its own
    /// generationConfig and history rules) builds the whole request body here.
    pub body_hook: Option<Box<dyn Fn(&Req) -> Json + Send + Sync>>,
    /// Keep a signature that arrives on an empty text part (agy-like; gemini-cli drops it).
    pub keep_empty_sig: bool,
}

impl Client {
    pub fn new(base_url: &str, auth: Auth, model: &str) -> Client {
        let is_sub = auth.is_subscription();
        let resolved_base = if base_url.is_empty() && is_sub {
            CLOUDCODE_BASE_URL
        } else {
            base_url
        };
        let user_agent = if is_sub {
            default_antigravity_user_agent()
        } else {
            format!("minimal-harness-gemini/{} ({}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH)
        };
        Client {
            base_url: resolved_base.trim_end_matches('/').to_string(),
            auth,
            model: model.to_string(),
            user_agent,
            cfg: wire::GenCfg::for_model(model),
            transport: Box::new(HttpTransport { proxy: None, timeout: Duration::from_secs(300) }),
            dump: None,
            delay_scale: 1.0,
            body_hook: None,
            keep_empty_sig: false,
        }
    }

    fn auth_headers(&self) -> Result<Vec<(&'static str, String)>, String> {
        match &self.auth {
            Auth::ApiKey(k) => Ok(vec![("x-goog-api-key", k.clone())]),
            Auth::Vertex { .. } => Err("Vertex AI auth is not implemented in minimal-harness (use a Gemini API key)".into()),
            Auth::SubscriptionOAuth | Auth::SubscriptionOAuthWith(_) => {
                let cfg = self.auth.subscription_cfg().unwrap();
                let store = match cfg.store {
                    Some(s) => s,
                    None => mh_auth::Store::for_provider(mh_auth::Provider::Agy).map_err(|e| e.to_string())?,
                };
                let clock = cfg.clock.unwrap_or(mh_auth::unix_now);
                let acct = match cfg.auth_transport {
                    Some(ref t) => mh_auth::fresh_account_in(&store, mh_auth::Provider::Agy, cfg.account.as_deref(), t.as_ref(), clock),
                    None => {
                        let t = mh_auth::CoreTransport::from_env(cfg.proxy.clone(), None);
                        mh_auth::fresh_account_in(&store, mh_auth::Provider::Agy, cfg.account.as_deref(), &t, clock)
                    }
                }
                .map_err(|e| format!("AGY subscription auth: {}", e))?;
                Ok(vec![("authorization", format!("Bearer {}", acct.access_token))])
            }
        }
    }

    fn headers(&self) -> Result<Vec<(&'static str, String)>, String> {
        let mut h = vec![("user-agent", self.user_agent.clone()), ("content-type", "application/json".to_string())];
        h.extend(self.auth_headers()?);
        Ok(h)
    }

    pub fn body(&self, r: &Req) -> Json {
        let mut inner = if let Some(f) = &self.body_hook {
            f(r)
        } else {
            let cfg = match r.purpose {
                Purpose::Step => self.cfg.with_effort(r.effort),
                // gemini-cli's `chat-compression-*` aliases carry no config of their own; captured
                // requests show the model's chat config (Gemini 3: chat-base-3, thinking HIGH).
                Purpose::Compaction => self.cfg.clone(),
                // Aux requests use the `base` alias: temperature 0, topP 1.
                Purpose::Aux => wire::GenCfg::base(),
            };
            wire::body(r, &cfg)
        };
        if let Some(cfg) = self.auth.subscription_cfg() {
            if !r.session.is_empty() && inner.get("sessionId").is_none() {
                inner.set("sessionId", r.session);
            }
            let request_type = match r.purpose {
                Purpose::Compaction => "checkpoint",
                _ => "agent",
            };
            let request_id = format!("agent-{:016x}-{:016x}", mh_core::util::now_ms(), mh_core::util::rand64());
            let project = if cfg.project.is_empty() { CLOUDCODE_PROJECT } else { cfg.project.as_str() };
            return Json::obj()
                .with("project", project)
                .with("requestId", request_id)
                .with("model", self.model.as_str())
                .with("userAgent", "antigravity")
                .with("requestType", request_type)
                .with("request", inner);
        }
        inner
    }

    fn url(&self, method: &str) -> String {
        format!("{}/{}/models/{}:{}", self.base_url, API_VERSION, self.model, method)
    }

    fn stream_url(&self) -> String {
        if self.auth.is_subscription() {
            format!("{}/v1internal:streamGenerateContent?alt=sse", self.base_url)
        } else {
            format!("{}?alt=sse", self.url("streamGenerateContent"))
        }
    }

    fn delay(&self, ms: u64) -> u64 {
        (ms as f64 * self.delay_scale) as u64
    }

    /// List usable model ids.
    /// - `ApiKey`: `GET /v1beta/models` (ids without the `models/` prefix that support generateContent).
    /// - `SubscriptionOAuth`: `POST /v1internal:fetchAvailableModels` with `{"project":"aicode-consumers"}`.
    pub fn list_models(&self) -> Result<Vec<String>, String> {
        if let Some(cfg) = self.auth.subscription_cfg() {
            let url = format!("{}/v1internal:fetchAvailableModels", self.base_url);
            let project = if cfg.project.is_empty() { CLOUDCODE_PROJECT } else { cfg.project.as_str() };
            let body = Json::obj().with("project", project).to_string();
            let r = self.transport.post(&url, &self.headers()?, body.as_bytes())?;
            let st = r.status;
            let txt = read_text(r.body, 8 << 20);
            if st / 100 != 2 {
                return Err(format!("Gemini HTTP {}: {}", st, error_message(&txt)));
            }
            let j = Json::parse(&txt).map_err(|e| format!("fetchAvailableModels: bad JSON: {}", e))?;
            let mut out = Vec::new();
            match j.get("models") {
                Some(Json::Obj(entries)) => {
                    for (k, _) in entries {
                        let id = k.trim_start_matches("models/").to_string();
                        if !id.is_empty() && !out.contains(&id) {
                            out.push(id);
                        }
                    }
                }
                Some(Json::Arr(items)) => {
                    for m in items {
                        let id = m
                            .as_str()
                            .or_else(|| m.str("name"))
                            .or_else(|| m.str("id"))
                            .or_else(|| m.str("model"))
                            .map(|s| s.trim_start_matches("models/").to_string());
                        if let Some(id) = id.filter(|s| !s.is_empty()) {
                            if !out.contains(&id) {
                                out.push(id);
                            }
                        }
                    }
                }
                _ => {}
            }
            out.sort();
            return Ok(out);
        }
        let mut out = Vec::new();
        let mut token = String::new();
        loop {
            let mut url = format!("{}/{}/models?pageSize=1000", self.base_url, API_VERSION);
            if !token.is_empty() {
                url.push_str("&pageToken=");
                url.push_str(&token);
            }
            let r = self.transport.get(&url, &self.headers()?)?;
            let st = r.status;
            let txt = read_text(r.body, 8 << 20);
            if st / 100 != 2 {
                return Err(format!("Gemini HTTP {}: {}", st, error_message(&txt)));
            }
            let j = Json::parse(&txt).map_err(|e| format!("models.list: bad JSON: {}", e))?;
            for m in j.get("models").and_then(|m| m.as_arr()).map(|v| v.as_slice()).unwrap_or(&[]) {
                let gen = m.get("supportedGenerationMethods").and_then(|g| g.as_arr()).map(|g| g.iter().any(|x| x.as_str() == Some("generateContent"))).unwrap_or(true);
                if let (Some(n), true) = (m.str("name"), gen) {
                    out.push(n.trim_start_matches("models/").to_string());
                }
            }
            match j.str("nextPageToken") {
                Some(t) if !t.is_empty() => token = t.to_string(),
                _ => return Ok(out),
            }
        }
    }
}

fn read_text(mut r: Box<dyn Read + Send>, limit: usize) -> String {
    let mut v = Vec::new();
    let _ = (&mut r).take(limit as u64).read_to_end(&mut v);
    String::from_utf8_lossy(&v).to_string()
}

/// `error.message` of a Google API error body, or the body itself.
pub fn error_message(body: &str) -> String {
    Json::parse(body).ok().and_then(|j| j.get("error").and_then(|e| e.str("message")).map(|s| s.to_string())).unwrap_or_else(|| body.trim().to_string())
}

/// `RetryInfo.retryDelay` ("12s", "0.5s") from a Google API error body, in ms.
pub fn retry_info_ms(body: &str) -> Option<u64> {
    let j = Json::parse(body).ok()?;
    for d in j.get("error")?.get("details")?.as_arr()? {
        if d.str("@type").map(|t| t.ends_with("google.rpc.RetryInfo")).unwrap_or(false) {
            let s = d.str("retryDelay")?;
            let secs: f64 = s.trim_end_matches('s').parse().ok()?;
            return Some((secs * 1000.0) as u64);
        }
    }
    None
}

fn jitter(ms: u64) -> u64 {
    let r = (mh_core::util::rand64() % 2001) as f64 / 1000.0 - 1.0; // [-1, 1]
    (ms as f64 + ms as f64 * 0.3 * r).max(0.0) as u64
}

impl Provider for Client {
    fn model(&self) -> &str {
        &self.model
    }

    fn stream(&self, r: &Req, on: &mut dyn FnMut(Ev)) -> Result<Reply, String> {
        let payload = self.body(r).to_string();
        if let Some(path) = &self.dump {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{}", payload);
            }
        }
        let url = self.stream_url();
        let headers = self.headers()?;
        let mut connect_attempt = 0u32; // failed attempts before a stream opened
        let mut stream_attempt = 0u32; // failed attempts after a stream opened (or invalid content)
        let mut connect_delay = CONNECT_INITIAL_MS;
        loop {
            if r.abort.load(Ordering::Relaxed) {
                return Err(ABORTED.into());
            }
            let (err, delay, max) = match self.transport.post(&url, &headers, payload.as_bytes()) {
                Err(e) => {
                    connect_attempt += 1;
                    let d = jitter(connect_delay);
                    connect_delay = (connect_delay * 2).min(CONNECT_MAX_MS);
                    (format!("Gemini request failed: {}", e), d, CONNECT_MAX_ATTEMPTS.saturating_sub(1))
                }
                Ok(resp) if resp.status / 100 != 2 => {
                    let st = resp.status;
                    let ra = resp.retry_after.clone();
                    let txt = read_text(resp.body, 1 << 20);
                    let e = format!("Gemini HTTP {}: {}", st, error_message(&txt));
                    if st != 429 && st < 500 {
                        return Err(e);
                    }
                    connect_attempt += 1;
                    // retry.ts ignores the HTTP Retry-After header; only the error body's
                    // RetryInfo counts: max(backoff, hint) + 0..20 %, capped at 30 s; a hint over
                    // 30 s fails the request (API-key path).
                    let _ = ra;
                    let d = match retry_info_ms(&txt) {
                        Some(ms) if ms > CONNECT_MAX_MS => return Err(e),
                        Some(ms) => {
                            let base = ms.max(connect_delay);
                            (base + base * (mh_core::util::rand64() % 201) / 1000).min(CONNECT_MAX_MS)
                        }
                        None => jitter(connect_delay),
                    };
                    connect_delay = (connect_delay * 2).min(CONNECT_MAX_MS);
                    (e, d, CONNECT_MAX_ATTEMPTS.saturating_sub(1))
                }
                Ok(resp) => match stream::translate_opts(resp.body, r.abort, on, self.keep_empty_sig) {
                    Ok(v) => return Ok(v),
                    Err(stream::Fail::Aborted) => return Err(ABORTED.into()),
                    Err(stream::Fail::Fatal(e)) => return Err(e),
                    Err(stream::Fail::Retry(e)) => {
                        let d = STREAM_INITIAL_MS << stream_attempt.min(16);
                        stream_attempt += 1;
                        (e, d, STREAM_MAX_ATTEMPTS - 1)
                    }
                },
            };
            let attempt = connect_attempt.max(stream_attempt);
            if connect_attempt > CONNECT_MAX_ATTEMPTS - 1 || stream_attempt > STREAM_MAX_ATTEMPTS - 1 {
                return Err(format!("{} (after {} attempts)", err, attempt));
            }
            let delay = self.delay(delay);
            eprintln!("minimal-harness: Gemini attempt failed ({}); retry {}/{} in {} ms", err, attempt, max, delay);
            on(Ev::Retry { attempt, max, delay_ms: delay, reason: &err });
            if !sleep_unless_aborted(delay, r.abort) {
                return Err(ABORTED.into());
            }
        }
    }
}

#[cfg(test)]
mod tests;
