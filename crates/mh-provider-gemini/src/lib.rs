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
use std::io::Read;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const API_VERSION: &str = "v1beta";

/// How requests are authenticated.
#[derive(Clone, Debug)]
pub enum Auth {
    /// Google AI Studio API key, sent as `x-goog-api-key` (what gemini-cli does for `gemini-api-key`).
    ApiKey(String),
    /// Vertex AI (project/location + ADC token). Interface only: not implemented.
    Vertex { project: String, location: String },
    /// Google AI Ultra / Pro subscription quota through Google OAuth. Interface only, deliberately
    /// not implemented: Google's third-party subscription pool (2026-12-09 .. 2027-01-09 pilot) is
    /// limited to named applications, and borrowing another client's OAuth identity is not allowed.
    /// Ultra subscribers can instead claim the monthly API credit in AI Studio and use an API key.
    SubscriptionOAuth,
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
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            auth,
            model: model.to_string(),
            user_agent: format!("minimal-harness-gemini/{} ({}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH),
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
            Auth::SubscriptionOAuth => Err("Google AI subscription sign-in is not available to minimal-harness: Google's third-party subscription quota is limited to named applications. Ultra subscribers can claim the monthly API credit in Google AI Studio and use that API key (GEMINI_API_KEY).".into()),
        }
    }

    fn headers(&self) -> Result<Vec<(&'static str, String)>, String> {
        let mut h = vec![("user-agent", self.user_agent.clone()), ("content-type", "application/json".to_string())];
        h.extend(self.auth_headers()?);
        Ok(h)
    }

    pub fn body(&self, r: &Req) -> Json {
        if let Some(f) = &self.body_hook {
            return f(r);
        }
        let cfg = match r.purpose {
            Purpose::Step => self.cfg.with_effort(r.effort),
            // gemini-cli's `chat-compression-*` aliases carry no config of their own; captured
            // requests show the model's chat config (Gemini 3: chat-base-3, thinking HIGH).
            Purpose::Compaction => self.cfg.clone(),
            // Aux requests use the `base` alias: temperature 0, topP 1.
            Purpose::Aux => wire::GenCfg::base(),
        };
        wire::body(r, &cfg)
    }

    fn url(&self, method: &str) -> String {
        format!("{}/{}/models/{}:{}", self.base_url, API_VERSION, self.model, method)
    }

    fn delay(&self, ms: u64) -> u64 {
        (ms as f64 * self.delay_scale) as u64
    }

    /// `GET /v1beta/models`: model ids (without the `models/` prefix) that support generateContent.
    pub fn list_models(&self) -> Result<Vec<String>, String> {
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
        let url = format!("{}?alt=sse", self.url("streamGenerateContent"));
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
