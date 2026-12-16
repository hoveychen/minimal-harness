//! Anthropic Claude Messages API provider (`POST {base}/v1/messages`).
//!
//! Supports both direct API keys (`x-api-key`) and Claude subscription OAuth via [`mh_auth`]
//! (`Authorization: Bearer <token>` + `anthropic-beta: oauth-2025-04-20`, with locked on-demand
//! refresh for rotating refresh tokens). Reuses the Anthropic Messages body serialization and SSE
//! parser from [`crate::deepseek`] without emitting any DeepSeek-specific headers.

use crate::deepseek::{backoff_ms, body_messages, translate_messages, MAX_RETRIES};
use mh_core::http;
use mh_core::json::Json;
use mh_core::msg::{Reply, ABORTED};
use mh_core::provider::{Ev, Provider, Req};
use mh_core::util::sleep_unless_aborted;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-6";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const ANTHROPIC_BETA: &str = mh_auth::claude::ANTHROPIC_BETA;

/// Authentication mode for the Anthropic Claude Messages API.
#[derive(Clone)]
pub enum Auth {
    /// Direct Anthropic API key (`x-api-key: <key>`).
    ApiKey(String),
    /// Claude subscription OAuth (`Authorization: Bearer <token>` + `anthropic-beta: oauth-2025-04-20`).
    ///
    /// Before every request, acquires the per-account lock via `mh_auth::fresh_account_in`,
    /// refreshing on demand when within the expiry margin and persisting any rotated refresh token.
    SubscriptionOAuth {
        /// Optional account selector (id, email, or account_id); `None` uses the active account.
        account: Option<String>,
        /// Optional custom credential store (default `mh_auth::Store::for_provider(Provider::Claude)`).
        store: Option<mh_auth::Store>,
        /// Optional custom OAuth refresh transport (default `mh_auth::CoreTransport::from_env`).
        transport: Option<Arc<dyn mh_auth::Transport>>,
        /// Optional clock override for deterministic tests (default `mh_auth::unix_now`).
        clock: Option<fn() -> u64>,
    },
}

impl Auth {
    /// Subscription OAuth using the default credential store and environment transport.
    pub fn subscription(account: Option<String>) -> Auth {
        Auth::SubscriptionOAuth { account, store: None, transport: None, clock: None }
    }

    /// Subscription OAuth with injectable store, transport, and clock for tests.
    pub fn subscription_with(
        account: Option<String>,
        store: mh_auth::Store,
        transport: Arc<dyn mh_auth::Transport>,
        clock: Option<fn() -> u64>,
    ) -> Auth {
        Auth::SubscriptionOAuth {
            account,
            store: Some(store),
            transport: Some(transport),
            clock,
        }
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::ApiKey(_) => f.debug_tuple("ApiKey").field(&"<redacted>").finish(),
            Auth::SubscriptionOAuth { account, store, transport, clock } => f
                .debug_struct("SubscriptionOAuth")
                .field("account", account)
                .field("store", store)
                .field("transport", &transport.as_ref().map(|_| "<custom>"))
                .field("clock", &clock.as_ref().map(|_| "<custom>"))
                .finish(),
        }
    }
}

/// Anthropic Claude Messages API client implementing [`mh_core::provider::Provider`].
#[derive(Clone)]
pub struct Client {
    pub base_url: String,
    pub auth: Auth,
    pub model: String,
    /// Forward proxy for LLM traffic (and OAuth refresh when no custom transport is injected).
    pub proxy: Option<String>,
    /// When set, every request body is appended (one JSON per line) to this file.
    pub dump: Option<String>,
    pub user_agent: String,
    /// Optional additional `anthropic-beta` feature flags (comma-joined after `oauth-2025-04-20`
    /// in subscription OAuth mode, or sent standalone in API key mode).
    pub extra_betas: Vec<String>,
}

impl Client {
    pub fn new(base_url: &str, auth: Auth, model: &str) -> Client {
        Client {
            base_url: base_url.to_string(),
            auth,
            model: model.to_string(),
            proxy: None,
            dump: None,
            user_agent: format!("minimal-harness/{}", env!("CARGO_PKG_VERSION")),
            extra_betas: Vec::new(),
        }
    }

    pub fn body(&self, r: &Req) -> Json {
        body_messages(&self.model, r)
    }

    fn beta_header(&self, include_oauth_beta: bool) -> Option<String> {
        let mut flags: Vec<&str> = Vec::new();
        if include_oauth_beta {
            flags.push(ANTHROPIC_BETA);
        }
        for flag in &self.extra_betas {
            let trimmed = flag.trim();
            if !trimmed.is_empty() && !flags.contains(&trimmed) {
                flags.push(trimmed);
            }
        }
        if flags.is_empty() {
            None
        } else {
            Some(flags.join(","))
        }
    }

    fn build_headers(&self) -> Result<Vec<(&'static str, String)>, String> {
        let mut headers = vec![
            ("user-agent", self.user_agent.clone()),
            ("content-type", "application/json".to_string()),
            ("accept", "text/event-stream".to_string()),
            ("anthropic-version", ANTHROPIC_VERSION.to_string()),
        ];
        match &self.auth {
            Auth::ApiKey(key) => {
                if key.is_empty() {
                    return Err("Claude API key is empty".into());
                }
                headers.push(("x-api-key", key.clone()));
                if let Some(beta) = self.beta_header(false) {
                    headers.push(("anthropic-beta", beta));
                }
            }
            Auth::SubscriptionOAuth { account, store, transport, clock } => {
                let acct = resolve_oauth_account(
                    account.as_deref(),
                    store.as_ref(),
                    transport.as_deref(),
                    *clock,
                    self.proxy.as_deref(),
                )?;
                headers.push(("authorization", format!("Bearer {}", acct.access_token)));
                if let Some(beta) = self.beta_header(true) {
                    headers.push(("anthropic-beta", beta));
                }
            }
        }
        Ok(headers)
    }
}

fn resolve_oauth_account(
    account: Option<&str>,
    store: Option<&mh_auth::Store>,
    transport: Option<&dyn mh_auth::Transport>,
    clock: Option<fn() -> u64>,
    proxy: Option<&str>,
) -> Result<mh_auth::Account, String> {
    let default_store;
    let store = match store {
        Some(s) => s,
        None => {
            default_store = mh_auth::Store::for_provider(mh_auth::Provider::Claude)
                .map_err(|e| format!("Claude auth error: {}", e))?;
            &default_store
        }
    };
    let default_transport;
    let transport: &dyn mh_auth::Transport = match transport {
        Some(t) => t,
        None => {
            default_transport = mh_auth::CoreTransport::from_env(proxy.map(String::from), None);
            &default_transport
        }
    };
    let clock_fn = clock.unwrap_or(mh_auth::unix_now);
    mh_auth::fresh_account_in(store, mh_auth::Provider::Claude, account, transport, clock_fn).map_err(|e| {
        if e.is_permanent() {
            format!("Claude auth failed ({}); please sign in again", e)
        } else {
            format!("Claude auth failed: {}", e)
        }
    })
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
        let base = self.base_url.trim_end_matches('/');
        let url = format!("{}/v1/messages", base);

        let mut retry = 0;
        loop {
            // Resolve auth before each attempt so expired OAuth tokens are refreshed under lock
            // and permanent failures (invalid_grant / needs_reauth) fail fast without retrying.
            let headers = self.build_headers()?;
            let req = http::Request {
                method: "POST",
                url: &url,
                headers,
                body: payload.as_bytes(),
                proxy: self.proxy.as_deref(),
                timeout: Duration::from_secs(300),
            };
            let (err, retry_after): (String, Option<String>) = match http::send(&req) {
                Err(e) => (format!("LLM 请求失败：{}", e), None),
                Ok(resp) if resp.status / 100 != 2 => {
                    let st = resp.status;
                    let ra = resp.header("retry-after").map(|s| s.to_string());
                    let raw = resp.read_all(1 << 20).unwrap_or_default();
                    let txt = String::from_utf8_lossy(&raw).to_string();
                    let msg = Json::parse(&txt)
                        .ok()
                        .and_then(|j| j.get("error").and_then(|e| e.str("message").map(|s| s.to_string())))
                        .unwrap_or(txt);
                    let e = format!("LLM HTTP {}：{}", st, msg);
                    if st != 429 && st < 500 {
                        return Err(e);
                    }
                    (e, ra)
                }
                Ok(resp) => match translate_messages(resp.body, r.abort, on) {
                    Ok(v) => return Ok(v),
                    Err(e) if e == ABORTED || e.starts_with("unsupported response block") => return Err(e),
                    Err(e) => (format!("LLM 流中断：{}", e), None),
                },
            };
            if r.abort.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(ABORTED.into());
            }
            retry += 1;
            if retry > MAX_RETRIES {
                return Err(format!("{}（已重试 {} 次）", err, MAX_RETRIES));
            }
            let delay = backoff_ms(retry, retry_after.as_deref());
            eprintln!("minimal-harness: LLM attempt failed ({}); retry {}/{} in {} ms", err, retry, MAX_RETRIES, delay);
            on(Ev::Retry { attempt: retry, max: MAX_RETRIES, delay_ms: delay, reason: &err });
            if !sleep_unless_aborted(delay, r.abort) {
                return Err(ABORTED.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mh_auth::{Account, AccountStatus, Provider as AuthProvider, Store};
    use mh_core::msg::{Block, Msg, Stop};
    use mh_core::provider::Purpose;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mh-provider-claude-{}-{}-{}",
            tag,
            std::process::id(),
            mh_core::util::rand64()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sse_ev(t: &str, d: &str) -> String {
        format!("event: {}\ndata: {}\n\n", t, d)
    }

    #[derive(Clone, Debug)]
    struct CapturedReq {
        request_line: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl CapturedReq {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    fn spawn_server(responses: Vec<(u16, String, Vec<String>)>) -> (u16, Arc<Mutex<Vec<CapturedReq>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_bg = captured.clone();
        std::thread::spawn(move || {
            for (idx, (status, content_type, chunks)) in responses.into_iter().enumerate() {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = vec![0u8; 1 << 16];
                let mut raw = Vec::new();
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    raw.extend_from_slice(&buf[..n]);
                    let txt = String::from_utf8_lossy(&raw);
                    if let Some(pos) = txt.find("\r\n\r\n") {
                        let cl: usize = txt[..pos]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.eq_ignore_ascii_case("content-length") {
                                    v.trim().parse().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        if raw.len() >= pos + 4 + cl {
                            let head = String::from_utf8_lossy(&raw[..pos]).to_string();
                            let body = String::from_utf8_lossy(&raw[pos + 4..pos + 4 + cl]).to_string();
                            let mut lines = head.lines();
                            let request_line = lines.next().unwrap_or("").to_string();
                            let headers = lines
                                .filter_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
                                })
                                .collect();
                            captured_bg.lock().unwrap().push(CapturedReq { request_line, headers, body });
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let reason = match status {
                    200 => "OK",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                if content_type.starts_with("text/event-stream") {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {} {}\r\ncontent-type: {}\r\ntransfer-encoding: chunked\r\n\r\n",
                        status, reason, content_type
                    );
                    for c in chunks {
                        let _ = write!(stream, "{:x}\r\n{}\r\n", c.len(), c);
                    }
                    let _ = write!(stream, "0\r\n\r\n");
                } else {
                    let body: String = chunks.concat();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {} {}\r\ncontent-type: {}\r\ncontent-length: {}\r\n\r\n{}",
                        status,
                        reason,
                        content_type,
                        body.len(),
                        body
                    );
                }
                let _ = idx;
            }
        });
        (port, captured)
    }

    fn simple_text_sse(text: &str) -> Vec<String> {
        vec![
            sse_ev(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":3}}}"#,
            ),
            sse_ev(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            sse_ev(
                "content_block_delta",
                &format!(
                    r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{}"}}}}"#,
                    text
                ),
            ),
            sse_ev(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
            ),
            sse_ev("message_stop", r#"{"type":"message_stop"}"#),
        ]
    }

    struct MockAuthTransport {
        status: u16,
        body: String,
        calls: AtomicUsize,
    }

    impl MockAuthTransport {
        fn new(status: u16, body: impl Into<String>) -> Arc<Self> {
            Arc::new(MockAuthTransport { status, body: body.into(), calls: AtomicUsize::new(0) })
        }
    }

    impl mh_auth::Transport for MockAuthTransport {
        fn send(&self, req: mh_auth::transport::Request) -> Result<mh_auth::transport::Response, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.url, mh_auth::claude::TOKEN_URL);
            Ok(mh_auth::transport::Response::from_bytes(
                self.status,
                vec![("content-type".into(), "application/json".into())],
                self.body.as_bytes().to_vec(),
            ))
        }
    }

    fn make_account(access_token: &str, refresh_token: Option<&str>, expires_at: u64) -> Account {
        Account {
            id: "claude-acct-1".into(),
            provider: AuthProvider::Claude,
            email: Some("alice@example.com".into()),
            name: Some("Alice".into()),
            account_id: Some("uuid-1".into()),
            plan: Some("Claude Max".into()),
            access_token: access_token.into(),
            refresh_token: refresh_token.map(String::from),
            id_token: None,
            expires_at,
            scopes: vec!["user:inference".into()],
            status: AccountStatus::Active,
            saved_at: 1_000,
        }
    }

    fn fixed_now() -> u64 {
        2_000
    }

    #[test]
    fn subscription_oauth_sends_bearer_and_beta_without_api_key_or_deepseek_headers() {
        let dir = tmpdir("oauth-headers");
        let store = Store::new(dir.clone());
        store.save(&make_account("sk-ant-oat01-valid", Some("rt-1"), 9_999)).unwrap();
        store.set_active("claude-acct-1").unwrap();

        let (port, captured) = spawn_server(vec![(200, "text/event-stream".into(), simple_text_sse("hi"))]);
        let transport = MockAuthTransport::new(200, "{}");

        let mut client = Client::new(
            &format!("http://127.0.0.1:{}", port),
            Auth::subscription_with(None, store, transport.clone(), Some(fixed_now)),
            DEFAULT_MODEL,
        );
        client.user_agent = "custom-ua/1.0".into();
        client.extra_betas = vec!["interleaved-thinking-2025-05-14".into()];

        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["hello".into()])];
        let req = Req {
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 128,
            effort: "off",
            session: "sess-1",
            purpose: Purpose::Compaction,
            abort: &abort,
        };
        let reply = client.stream(&req, &mut |_| {}).expect("oauth stream succeeds");
        assert!(matches!(&reply.blocks[..], [Block::Text(t)] if t == "hi"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0, "fresh token does not refresh");

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let r0 = &reqs[0];
        assert_eq!(r0.request_line, "POST /v1/messages HTTP/1.1");
        assert_eq!(r0.header("authorization"), Some("Bearer sk-ant-oat01-valid"));
        assert_eq!(r0.header("anthropic-beta"), Some("oauth-2025-04-20,interleaved-thinking-2025-05-14"));
        assert_eq!(r0.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(r0.header("user-agent"), Some("custom-ua/1.0"));
        assert!(r0.header("x-api-key").is_none(), "must not send x-api-key in OAuth mode");
        assert!(
            r0.headers.iter().all(|(k, _)| !k.starts_with("x-deepseek-harness-")),
            "must not send DeepSeek-specific headers: {:?}",
            r0.headers
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_oauth_token_refreshes_and_persists_rotated_refresh_token() {
        let dir = tmpdir("oauth-refresh");
        let store = Store::new(dir.clone());
        // expires_at = 2100 is within REFRESH_MARGIN_SECS (300) of fixed_now() = 2000
        store.save(&make_account("sk-ant-oat01-old", Some("rt-old"), 2_100)).unwrap();
        store.set_active("claude-acct-1").unwrap();

        let transport = MockAuthTransport::new(
            200,
            r#"{"access_token":"sk-ant-oat01-new","refresh_token":"rt-rotated","expires_in":3600,"token_type":"Bearer"}"#,
        );
        let (port, captured) = spawn_server(vec![(200, "text/event-stream".into(), simple_text_sse("refreshed"))]);

        let client = Client::new(
            &format!("http://127.0.0.1:{}", port),
            Auth::subscription_with(None, store.clone(), transport.clone(), Some(fixed_now)),
            DEFAULT_MODEL,
        );

        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["ping".into()])];
        let req = Req {
            system: "",
            messages: &msgs,
            tools: &[],
            max_tokens: 64,
            effort: "off",
            session: "sess-2",
            purpose: Purpose::Step,
            abort: &abort,
        };
        let reply = client.stream(&req, &mut |_| {}).expect("refresh + stream succeeds");
        assert!(matches!(&reply.blocks[..], [Block::Text(t)] if t == "refreshed"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1, "token refresh should run once");

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].header("authorization"), Some("Bearer sk-ant-oat01-new"));
        assert_eq!(reqs[0].header("anthropic-beta"), Some("oauth-2025-04-20"));

        // Verify rotated refresh_token and new access_token were persisted to disk.
        let reloaded = store.load("claude-acct-1").unwrap().expect("account exists");
        assert_eq!(reloaded.access_token, "sk-ant-oat01-new");
        assert_eq!(reloaded.refresh_token.as_deref(), Some("rt-rotated"));
        assert_eq!(reloaded.expires_at, 2_000 + 3_600);
        assert_eq!(reloaded.status, AccountStatus::Active);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_grant_surfaces_clear_permanent_error_and_marks_needs_reauth() {
        let dir = tmpdir("invalid-grant");
        let store = Store::new(dir.clone());
        store.save(&make_account("sk-ant-oat01-expired", Some("rt-revoked"), 1_500)).unwrap();
        store.set_active("claude-acct-1").unwrap();

        let transport = MockAuthTransport::new(
            400,
            r#"{"error":"invalid_grant","error_description":"Refresh token has been revoked"}"#,
        );
        // Unreachable port — stream() must fail during auth before making any HTTP call.
        let client = Client::new(
            "http://127.0.0.1:1",
            Auth::subscription_with(None, store.clone(), transport.clone(), Some(fixed_now)),
            DEFAULT_MODEL,
        );

        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["hello".into()])];
        let req = Req {
            system: "",
            messages: &msgs,
            tools: &[],
            max_tokens: 64,
            effort: "off",
            session: "sess-3",
            purpose: Purpose::Step,
            abort: &abort,
        };
        let err = client.stream(&req, &mut |_| {}).err().expect("invalid_grant must fail");
        assert!(err.contains("invalid_grant"), "expected invalid_grant in error: {}", err);
        assert!(err.contains("Refresh token has been revoked"), "expected description in error: {}", err);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

        let reloaded = store.load("claude-acct-1").unwrap().expect("account exists");
        assert_eq!(reloaded.status, AccountStatus::NeedsReauth);
        assert!(reloaded.access_token.is_empty());
        assert!(reloaded.refresh_token.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sse_roundtrip_parses_thinking_text_and_tool_use() {
        let sse_chunks = vec![
            sse_ev(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":25}}}"#,
            ),
            sse_ev(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 1; "}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 2"}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_abc"}}"#,
            ),
            sse_ev("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            sse_ev(
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Let me "}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"check."}}"#,
            ),
            sse_ev("content_block_stop", r#"{"type":"content_block_stop","index":1}"#),
            sse_ev(
                "content_block_start",
                r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_01","name":"read"}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            ),
            sse_ev(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"foo.rs\"}"}}"#,
            ),
            sse_ev("content_block_stop", r#"{"type":"content_block_stop","index":2}"#),
            sse_ev(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
            ),
            sse_ev("message_stop", r#"{"type":"message_stop"}"#),
        ];

        let (port, _captured) = spawn_server(vec![(200, "text/event-stream".into(), sse_chunks)]);
        let client = Client::new(&format!("http://127.0.0.1:{}", port), Auth::ApiKey("sk-ant-api-test".into()), DEFAULT_MODEL);

        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["read foo.rs".into()])];
        let req = Req {
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 256,
            effort: "high",
            session: "sess-4",
            purpose: Purpose::Step,
            abort: &abort,
        };

        let mut events = Vec::new();
        let reply = client
            .stream(&req, &mut |ev| match ev {
                Ev::Reasoning(s) => events.push(format!("R:{}", s)),
                Ev::Text(s) => events.push(format!("T:{}", s)),
                Ev::ToolStart { id, name } => events.push(format!("TS:{}:{}", id, name)),
                Ev::ToolArgs(s) => events.push(format!("TA:{}", s)),
                Ev::Retry { attempt, .. } => events.push(format!("RETRY:{}", attempt)),
            })
            .expect("sse roundtrip succeeds");

        assert_eq!(reply.stop, Stop::ToolUse);
        assert_eq!(reply.usage.prompt, 125);
        assert_eq!(reply.usage.cache_hit, 25);
        assert_eq!(reply.usage.output, 42);
        assert_eq!(reply.blocks.len(), 3);
        assert!(matches!(
            &reply.blocks[0],
            Block::Reasoning { text, sig } if text == "step 1; step 2" && sig.as_deref() == Some("sig_abc")
        ));
        assert!(matches!(&reply.blocks[1], Block::Text(t) if t == "Let me check."));
        assert!(matches!(
            &reply.blocks[2],
            Block::ToolCall { id, name, args } if id == "toolu_01" && name == "read" && args == r#"{"path":"foo.rs"}"#
        ));
        assert_eq!(
            events,
            vec![
                "R:step 1; ",
                "R:step 2",
                "T:Let me ",
                "T:check.",
                "TS:toolu_01:read",
                r#"TA:{"path":"#,
                r#"TA:"foo.rs"}"#,
            ]
        );
    }

    #[test]
    fn api_key_mode_sends_x_api_key_without_bearer_or_deepseek_headers() {
        let (port, captured) = spawn_server(vec![(200, "text/event-stream".into(), simple_text_sse("ok"))]);
        let client = Client::new(
            &format!("http://127.0.0.1:{}", port),
            Auth::ApiKey("sk-ant-api03-secret".into()),
            "claude-opus-4-6",
        );

        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["hello".into()])];
        let req = Req {
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 128,
            effort: "off",
            session: "sess-5",
            purpose: Purpose::Step,
            abort: &abort,
        };
        let reply = client.stream(&req, &mut |_| {}).expect("api key stream succeeds");
        assert!(matches!(&reply.blocks[..], [Block::Text(t)] if t == "ok"));
        assert_eq!(client.model(), "claude-opus-4-6");

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let r0 = &reqs[0];
        assert_eq!(r0.request_line, "POST /v1/messages HTTP/1.1");
        assert_eq!(r0.header("x-api-key"), Some("sk-ant-api03-secret"));
        assert_eq!(r0.header("anthropic-version"), Some("2023-06-01"));
        assert!(r0.header("authorization").is_none(), "must not send Authorization in ApiKey mode");
        assert!(r0.header("anthropic-beta").is_none(), "no extra beta configured");
        assert!(
            r0.headers.iter().all(|(k, _)| !k.starts_with("x-deepseek-harness-")),
            "must not send DeepSeek-specific headers: {:?}",
            r0.headers
        );
        let body = Json::parse(&r0.body).unwrap();
        assert_eq!(body.str("model"), Some("claude-opus-4-6"));
    }

    #[test]
    fn retries_on_500_then_succeeds() {
        let (port, captured) = spawn_server(vec![
            (500, "application/json".into(), vec![r#"{"error":{"message":"overloaded"}}"#.into()]),
            (200, "text/event-stream".into(), simple_text_sse("recovered")),
        ]);
        let client = Client::new(&format!("http://127.0.0.1:{}", port), Auth::ApiKey("sk-test".into()), DEFAULT_MODEL);
        let abort = AtomicBool::new(false);
        let msgs = vec![Msg::User(vec!["hi".into()])];
        let req = Req {
            system: "",
            messages: &msgs,
            tools: &[],
            max_tokens: 32,
            effort: "off",
            session: "sess-6",
            purpose: Purpose::Step,
            abort: &abort,
        };
        let mut retries = 0;
        let reply = client
            .stream(&req, &mut |ev| {
                if matches!(ev, Ev::Retry { .. }) {
                    retries += 1;
                }
            })
            .expect("recovers after 500");
        assert_eq!(retries, 1);
        assert_eq!(captured.lock().unwrap().len(), 2);
        assert!(matches!(&reply.blocks[..], [Block::Text(t)] if t == "recovered"));
    }
}
