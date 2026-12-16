use super::stream::{translate, Acc, Fail};
use super::wire::{self, GenCfg};
use super::*;
use mh_core::msg::{Block, Msg, Stop, ToolDef};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

const CAP4: &str = include_str!("../tests/fixtures/gemini-cli-cap4.jsonl");
const SCRIPT: &str = include_str!("../tests/fixtures/script_red.json");

fn req<'a>(system: &'a str, messages: &'a [Msg], tools: &'a [ToolDef], abort: &'a AtomicBool) -> Req<'a> {
    Req { system, messages, tools, max_tokens: 0, effort: "high", session: "s", purpose: Purpose::Step, abort }
}

fn sse_body(chunks: &[Json]) -> Vec<u8> {
    chunks.iter().map(|c| format!("data: {}\r\n\r\n", c.to_string())).collect::<String>().into_bytes()
}

fn run(chunks: &[Json], stamp: u64) -> Reply {
    let mut acc = Acc::with_stamp(stamp);
    for c in chunks {
        acc.chunk(c, &mut |_| {}).unwrap();
    }
    acc.finish().unwrap()
}

/// The `{name}_{ms}_{n}` id gemini-cli synthesized in a fixture body: returns ms.
fn stamp_of(body: &Json, nth_model: usize) -> u64 {
    let c = body.get("contents").unwrap().as_arr().unwrap();
    let m = c.iter().filter(|x| x.str("role") == Some("model")).nth(nth_model).unwrap();
    let fc = m.get("parts").unwrap().as_arr().unwrap().iter().find_map(|p| p.get("functionCall")).unwrap();
    let id = fc.str("id").unwrap();
    id.rsplitn(3, '_').nth(1).unwrap().parse().unwrap()
}

fn response_text(body: &Json, nth_user_tool: usize) -> String {
    let c = body.get("contents").unwrap().as_arr().unwrap();
    let u = c.iter().filter(|x| x.str("role") == Some("user") && x.get("parts").unwrap().as_arr().unwrap()[0].get("functionResponse").is_some()).nth(nth_user_tool).unwrap();
    u.get("parts").unwrap().as_arr().unwrap()[0].get("functionResponse").unwrap().get("response").unwrap().str("output").unwrap().to_string()
}

/// Same inputs as gemini-cli's run (system text, tool declarations and the session-context user turn
/// taken from its first request; model turns rebuilt by feeding the scripted SSE chunks through our
/// stream parser): every request body must equal gemini-cli's byte for byte.
#[test]
fn bodies_match_gemini_cli_byte_for_byte() {
    let lines: Vec<&str> = CAP4.lines().collect();
    assert_eq!(lines.len(), 3);
    let first = Json::parse(lines[0]).unwrap();
    let system = first.get("systemInstruction").unwrap().get("parts").unwrap().as_arr().unwrap()[0].str("text").unwrap().to_string();
    let tools: Vec<ToolDef> = first.get("tools").unwrap().as_arr().unwrap()[0]
        .get("functionDeclarations")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .map(|d| ToolDef { name: d.str("name").unwrap().into(), description: d.str("description").unwrap().into(), schema: d.get("parametersJsonSchema").unwrap().clone() })
        .collect();
    let user: Vec<String> = first.get("contents").unwrap().as_arr().unwrap()[0].get("parts").unwrap().as_arr().unwrap().iter().map(|p| p.str("text").unwrap().to_string()).collect();
    let script = Json::parse(SCRIPT).unwrap();
    let streams = script.get("stream").unwrap().as_arr().unwrap();
    let cfg = GenCfg::for_model("gemini-3.5-flash");
    let abort = AtomicBool::new(false);

    let mut msgs = vec![Msg::User(user)];
    assert_eq!(wire::body(&req(&system, &msgs, &tools, &abort), &cfg).to_string(), lines[0]);

    for step in 0..2 {
        let want = Json::parse(lines[step + 1]).unwrap();
        let reply = run(streams[step].as_arr().unwrap(), stamp_of(&want, step));
        assert_eq!(reply.stop, Stop::ToolUse);
        let id = reply.blocks.iter().find_map(|b| if let Block::ToolCall { id, .. } = b { Some(id.clone()) } else { None }).unwrap();
        msgs.push(Msg::Assistant(reply.blocks));
        msgs.push(Msg::Tool { id, content: response_text(&want, step), is_error: false, parts: vec![] });
        assert_eq!(wire::body(&req(&system, &msgs, &tools, &abort), &cfg).to_string(), lines[step + 1], "request {}", step + 2);
    }
}

#[test]
fn thoughts_and_signatures() {
    let c = |parts: Json| Json::obj().with("candidates", Json::Arr(vec![Json::obj().with("content", Json::obj().with("role", "model").with("parts", parts))]));
    let p = |s: &str| Json::parse(s).unwrap();
    let mut chunks = vec![
        c(p(r#"[{"text":"plan","thought":true,"thoughtSignature":"dropped"}]"#)),
        c(p(r#"[{"text":" more","thought":true}]"#)),
        c(p(r#"[{"text":"Hel","thoughtSignature":"T1"}]"#)),
        c(p(r#"[{"text":"lo","thoughtSignature":"lost"}]"#)),
        c(p(r#"[{"functionCall":{"name":"a","args":{"x":1}}},{"functionCall":{"name":"b","args":{}},"thoughtSignature":"S2"}]"#)),
        c(p(r#"[{"text":"","thoughtSignature":"empty"}]"#)),
    ];
    chunks.push(p(r#"{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"cachedContentTokenCount":4,"candidatesTokenCount":3,"thoughtsTokenCount":2}}"#));
    let r = run(&chunks, 7);
    assert_eq!(r.stop, Stop::ToolUse);
    assert_eq!((r.usage.prompt, r.usage.cache_hit, r.usage.output), (10, 4, 5));
    let shape: Vec<String> = r
        .blocks
        .iter()
        .map(|b| match b {
            Block::Reasoning { text, sig } => format!("R({},{:?})", text, sig),
            Block::Text(t) => format!("T({})", t),
            Block::ToolCall { id, name, args } => format!("C({},{},{})", id, name, args),
        })
        .collect();
    assert_eq!(shape, vec!["R(plan more,None)", "R(,Some(\"T1\"))", "T(Hello)", "C(a_7_0,a,{\"x\":1})", "R(,Some(\"S2\"))", "C(b_7_1,b,{})"]);
    // replay: thought text gone, T1 on the text, first call gets the synthetic signature, S2 stays on b
    let parts = wire::contents(&[Msg::Assistant(r.blocks)]);
    assert_eq!(
        parts[0].to_string(),
        r#"{"parts":[{"text":"Hello","thoughtSignature":"T1"},{"functionCall":{"id":"a_7_0","args":{"x":1},"name":"a"},"thoughtSignature":"skip_thought_signature_validator"},{"functionCall":{"id":"b_7_1","args":{},"name":"b"},"thoughtSignature":"S2"}],"role":"model"}"#
    );
}

#[test]
fn tool_results_group_into_one_user_turn() {
    let msgs = vec![
        Msg::Assistant(vec![Block::ToolCall { id: "1".into(), name: "read_file".into(), args: "{}".into() }, Block::ToolCall { id: "2".into(), name: "glob".into(), args: "{}".into() }]),
        Msg::Tool { id: "1".into(), content: "ok".into(), is_error: false, parts: vec![] },
        Msg::Tool { id: "2".into(), content: "bad".into(), is_error: true, parts: vec![] },
    ];
    let c = wire::contents(&msgs);
    assert_eq!(c.len(), 2);
    assert_eq!(
        c[1].to_string(),
        r#"{"parts":[{"functionResponse":{"id":"1","name":"read_file","response":{"output":"ok"}}},{"functionResponse":{"id":"2","name":"glob","response":{"error":"bad"}}}],"role":"user"}"#
    );
}

#[test]
fn stream_validation() {
    let p = |s: &str| Json::parse(s).unwrap();
    let fin = |chunks: &[&str]| {
        let mut a = Acc::with_stamp(0);
        for c in chunks {
            a.chunk(&p(c), &mut |_| {})?;
        }
        a.finish()
    };
    let text = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]}}]}"#;
    let thought = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hm","thought":true}]}}]}"#;
    assert!(matches!(fin(&[text]), Err(Fail::Retry(e)) if e.contains("NO_FINISH_REASON")));
    assert!(matches!(fin(&[thought, r#"{"candidates":[{"finishReason":"STOP"}]}"#]), Err(Fail::Retry(e)) if e.contains("THINKING_ONLY_RESPONSE")));
    assert!(matches!(fin(&[r#"{"candidates":[{"finishReason":"SAFETY"}]}"#]), Err(Fail::Retry(e)) if e.contains("SAFETY_BLOCKED")));
    assert!(matches!(fin(&[r#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#]), Err(Fail::Retry(e)) if e.contains("MALFORMED")));
    assert!(matches!(fin(&[r#"{"promptFeedback":{"blockReason":"PROHIBITED_CONTENT"}}"#]), Err(Fail::Retry(e)) if e.contains("NO_FINISH_REASON") && e.contains("PROHIBITED_CONTENT")));
    assert!(matches!(fin(&[r#"{"error":{"code":503,"message":"overloaded"}}"#]), Err(Fail::Retry(e)) if e.contains("overloaded")));
    let r = fin(&[text, r#"{"candidates":[{"content":{"role":"model","parts":[{"text":" there"}]},"finishReason":"MAX_TOKENS"}]}"#]).unwrap();
    assert_eq!(r.stop, Stop::MaxTokens);
    assert!(matches!(&r.blocks[..], [Block::Text(t)] if t == "hi there"));
    assert_eq!(fin(&[r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"<!-- x -->​"}]},"finishReason":"STOP"}]}"#]).err(), Some(Fail::Retry("Model stream ended with empty response text. (NO_RESPONSE_TEXT)".into())));
}

#[test]
fn sse_framing() {
    let abort = AtomicBool::new(false);
    let raw = b"data: {\"a\":1}\n\n: comment\nevent: x\ndata: {\"b\":\ndata: 2}\r\n\r\ndata: {\"c\":3}";
    let mut got = Vec::new();
    stream::sse(&raw[..], &abort, |d| {
        got.push(d.to_string());
        Ok(())
    })
    .unwrap();
    assert_eq!(got, vec!["{\"a\":1}", "{\"b\":\n2}", "{\"c\":3}"]);
}

/// A scripted transport: each call pops the next (status, body).
struct Fake {
    replies: Mutex<Vec<(u16, Vec<u8>)>>,
    seen: Mutex<Vec<(String, Vec<(String, String)>, String)>>,
}

impl Transport for Fake {
    fn post(&self, url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<HttpResp, String> {
        self.seen.lock().unwrap().push((url.into(), headers.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), String::from_utf8_lossy(body).into()));
        let mut r = self.replies.lock().unwrap();
        if r.is_empty() {
            return Err("connection refused".into());
        }
        let (status, body) = r.remove(0);
        Ok(HttpResp { status, retry_after: None, body: Box::new(std::io::Cursor::new(body)) })
    }
    fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResp, String> {
        self.post(url, headers, b"")
    }
}

fn client(replies: Vec<(u16, Vec<u8>)>) -> (Client, &'static Fake) {
    let fake: &'static Fake = Box::leak(Box::new(Fake { replies: Mutex::new(replies), seen: Mutex::new(vec![]) }));
    struct Ref(&'static Fake);
    impl Transport for Ref {
        fn post(&self, u: &str, h: &[(&str, String)], b: &[u8]) -> Result<HttpResp, String> {
            self.0.post(u, h, b)
        }
        fn get(&self, u: &str, h: &[(&str, String)]) -> Result<HttpResp, String> {
            self.0.get(u, h)
        }
    }
    let mut c = Client::new("http://mock", Auth::ApiKey("k".into()), "gemini-4-neon");
    c.transport = Box::new(Ref(fake));
    c.delay_scale = 0.0;
    (c, fake)
}

fn ok_stream() -> Vec<u8> {
    sse_body(&[Json::parse(r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}]}"#).unwrap()])
}

#[test]
fn retries_5xx_and_invalid_streams_then_succeeds() {
    let thinking_only = sse_body(&[Json::parse(r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"x","thought":true}]},"finishReason":"STOP"}]}"#).unwrap()]);
    let (c, fake) = client(vec![(503, br#"{"error":{"code":503,"message":"The model is overloaded."}}"#.to_vec()), (200, thinking_only), (200, ok_stream())]);
    let abort = AtomicBool::new(false);
    let msgs = vec![Msg::User(vec!["hi".into()])];
    let mut retries = Vec::new();
    let r = c.stream(&req("sys", &msgs, &[], &abort), &mut |e| {
        if let Ev::Retry { reason, .. } = e {
            retries.push(reason.to_string())
        }
    });
    assert!(matches!(&r.unwrap().blocks[..], [Block::Text(t)] if t == "done"));
    assert_eq!(retries.len(), 2);
    assert!(retries[0].contains("503") && retries[1].contains("THINKING_ONLY"));
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen[0].0, "http://mock/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse");
    assert!(seen[0].1.iter().any(|(k, v)| k == "x-goog-api-key" && v == "k"));
    assert!(seen.iter().all(|s| s.2 == seen[0].2), "retries resend the same body");
}

#[test]
fn client_errors_are_fatal_and_invalid_content_gives_up_after_4_attempts() {
    let (c, fake) = client(vec![(400, br#"{"error":{"code":400,"message":"API key not valid."}}"#.to_vec())]);
    let abort = AtomicBool::new(false);
    let msgs = vec![Msg::User(vec!["hi".into()])];
    let e = c.stream(&req("", &msgs, &[], &abort), &mut |_| {}).err().unwrap();
    assert_eq!(e, "Gemini HTTP 400: API key not valid.");
    assert_eq!(fake.seen.lock().unwrap().len(), 1);

    let empty = sse_body(&[Json::parse(r#"{"candidates":[{"finishReason":"STOP"}]}"#).unwrap()]);
    let (c, fake) = client(vec![(200, empty.clone()); 6]);
    let e = c.stream(&req("", &msgs, &[], &abort), &mut |_| {}).err().unwrap();
    assert!(e.contains("NO_RESPONSE_TEXT") && e.contains("after 4 attempts"), "{}", e);
    assert_eq!(fake.seen.lock().unwrap().len(), 4);
}

struct MockAuthTransport {
    replies: Mutex<Vec<(u16, String)>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl mh_auth::Transport for MockAuthTransport {
    fn send(&self, req: mh_auth::transport::Request) -> Result<mh_auth::transport::Response, String> {
        self.seen.lock().unwrap().push((req.url, String::from_utf8_lossy(&req.body).into_owned()));
        let mut r = self.replies.lock().unwrap();
        let (status, body) = if r.is_empty() { (500, "{}".into()) } else { r.remove(0) };
        Ok(mh_auth::transport::Response { status, headers: vec![], body: Box::new(std::io::Cursor::new(body.into_bytes())) })
    }
}

fn temp_store(tag: &str) -> mh_auth::Store {
    let dir = std::env::temp_dir().join(format!("mh-gemini-test-{}-{:x}", tag, mh_core::util::rand64()));
    std::fs::create_dir_all(&dir).unwrap();
    mh_auth::Store::new(dir)
}

fn agy_account(access_token: &str, expires_at: u64) -> mh_auth::Account {
    mh_auth::Account {
        id: "alice@example.com".into(),
        provider: mh_auth::Provider::Agy,
        email: Some("alice@example.com".into()),
        name: Some("Alice".into()),
        account_id: None,
        plan: Some("Antigravity".into()),
        access_token: access_token.into(),
        refresh_token: Some("rt-stable-123".into()),
        id_token: None,
        expires_at,
        scopes: vec!["openid".into()],
        status: mh_auth::AccountStatus::Active,
        saved_at: 1_700_000_000,
    }
}

fn sub_client(cfg: SubscriptionOAuth, replies: Vec<(u16, Vec<u8>)>) -> (Client, &'static Fake) {
    let fake: &'static Fake = Box::leak(Box::new(Fake { replies: Mutex::new(replies), seen: Mutex::new(vec![]) }));
    struct Ref(&'static Fake);
    impl Transport for Ref {
        fn post(&self, u: &str, h: &[(&str, String)], b: &[u8]) -> Result<HttpResp, String> {
            self.0.post(u, h, b)
        }
        fn get(&self, u: &str, h: &[(&str, String)]) -> Result<HttpResp, String> {
            self.0.get(u, h)
        }
    }
    let mut c = Client::new("http://mock", Auth::SubscriptionOAuthWith(cfg), "gemini-4-neon");
    c.transport = Box::new(Ref(fake));
    c.delay_scale = 0.0;
    (c, fake)
}

#[test]
fn subscription_oauth_stream_envelope_headers_and_sse_unwrap() {
    let store = temp_store("stream");
    let acct = agy_account("ya29.valid-token", 2_000_000_000);
    store.save(&acct).unwrap();
    store.set_active(&acct.id).unwrap();

    let wrapped_sse = sse_body(&[
        Json::parse(r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"hello "}]}}]},"traceId":"tr-1"}"#).unwrap(),
        Json::parse(r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"world"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":3,"candidatesTokenCount":5,"thoughtsTokenCount":2}},"traceId":"tr-1"}"#).unwrap(),
    ]);
    let cfg = SubscriptionOAuth::new().with_store(store.clone()).with_clock(|| 1_700_000_000);
    let (c, fake) = sub_client(cfg, vec![(200, wrapped_sse.clone()), (200, wrapped_sse)]);
    assert!(c.user_agent.contains("antigravity"), "default UA must contain antigravity: {}", c.user_agent);

    let abort = AtomicBool::new(false);
    let msgs = vec![Msg::User(vec!["hi".into()])];
    let r = c.stream(&req("sys", &msgs, &[], &abort), &mut |_| {}).unwrap();
    assert_eq!(r.stop, Stop::End);
    assert!(matches!(&r.blocks[..], [Block::Text(t)] if t == "hello world"));
    assert_eq!((r.usage.prompt, r.usage.cache_hit, r.usage.output), (12, 3, 7));

    // Also verify Purpose::Compaction sets requestType = "checkpoint".
    let compact_req = Req { system: "sys", messages: &msgs, tools: &[], max_tokens: 0, effort: "medium", session: "sess-99", purpose: Purpose::Compaction, abort: &abort };
    c.stream(&compact_req, &mut |_| {}).unwrap();

    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "http://mock/v1internal:streamGenerateContent?alt=sse");
    assert!(seen[0].1.iter().any(|(k, v)| k == "authorization" && v == "Bearer ya29.valid-token"));
    assert!(!seen[0].1.iter().any(|(k, _)| k == "x-goog-api-key"));
    assert!(seen[0].1.iter().any(|(k, v)| k == "user-agent" && v.contains("antigravity")));

    let env0 = Json::parse(&seen[0].2).unwrap();
    assert_eq!(env0.str("project"), Some("aicode-consumers"));
    assert!(env0.str("requestId").is_some_and(|s| !s.is_empty()));
    assert_eq!(env0.str("model"), Some("gemini-4-neon"));
    assert_eq!(env0.str("userAgent"), Some("antigravity"));
    assert_eq!(env0.str("requestType"), Some("agent"));
    let inner0 = env0.get("request").unwrap();
    assert_eq!(inner0.str("sessionId"), Some("s"));
    assert!(inner0.get("contents").is_some());

    let env1 = Json::parse(&seen[1].2).unwrap();
    assert_eq!(env1.str("requestType"), Some("checkpoint"));
    assert_eq!(env1.get("request").unwrap().str("sessionId"), Some("sess-99"));

    let _ = std::fs::remove_dir_all(&store.dir);
}

#[test]
fn subscription_oauth_auto_refreshes_expiring_token() {
    let store = temp_store("refresh");
    // expires_at - now = 100s <= 300s refresh margin -> must refresh.
    let acct = agy_account("ya29.old-token", 1_700_000_100);
    store.save(&acct).unwrap();
    store.set_active(&acct.id).unwrap();

    let auth_t = Arc::new(MockAuthTransport {
        replies: Mutex::new(vec![(200, r#"{"access_token":"ya29.fresh-token","expires_in":3600,"token_type":"Bearer"}"#.into())]),
        seen: Mutex::new(vec![]),
    });
    let wrapped_sse = sse_body(&[Json::parse(r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"refreshed"}]},"finishReason":"STOP"}]}}"#).unwrap()]);
    let cfg = SubscriptionOAuth::new().with_store(store.clone()).with_transport(auth_t.clone()).with_clock(|| 1_700_000_000);
    let (c, fake) = sub_client(cfg, vec![(200, wrapped_sse)]);

    let abort = AtomicBool::new(false);
    let msgs = vec![Msg::User(vec!["ping".into()])];
    let r = c.stream(&req("sys", &msgs, &[], &abort), &mut |_| {}).unwrap();
    assert!(matches!(&r.blocks[..], [Block::Text(t)] if t == "refreshed"));

    // Verify refresh endpoint was called and new token was sent + persisted.
    let auth_seen = auth_t.seen.lock().unwrap();
    assert_eq!(auth_seen.len(), 1);
    assert_eq!(auth_seen[0].0, mh_auth::agy::TOKEN_URL);
    assert!(auth_seen[0].1.contains("grant_type=refresh_token"));
    assert!(auth_seen[0].1.contains("refresh_token=rt-stable-123"));

    let api_seen = fake.seen.lock().unwrap();
    assert!(api_seen[0].1.iter().any(|(k, v)| k == "authorization" && v == "Bearer ya29.fresh-token"));

    let saved = store.load(&acct.id).unwrap().unwrap();
    assert_eq!(saved.access_token, "ya29.fresh-token");
    assert_eq!(saved.refresh_token.as_deref(), Some("rt-stable-123"));
    assert_eq!(saved.expires_at, 1_700_003_600);

    let _ = std::fs::remove_dir_all(&store.dir);
}

#[test]
fn subscription_oauth_fetch_available_models_map_and_array() {
    let store = temp_store("models");
    let acct = agy_account("ya29.models-token", 2_000_000_000);
    store.save(&acct).unwrap();
    store.set_active(&acct.id).unwrap();

    let cfg = SubscriptionOAuth::new().with_store(store.clone()).with_clock(|| 1_700_000_000);
    let (c, fake) = sub_client(
        cfg,
        vec![
            (200, br#"{"models":{"gemini-4-neon":{"displayName":"Gemini 4 Neon"},"models/claude-sonnet-4-5":{}}}"#.to_vec()),
            (200, br#"{"models":[{"name":"models/gemini-4-carbon"},{"id":"gemini-4-hydrogen"},"gemini-2.5-pro"]}"#.to_vec()),
        ],
    );

    let ms1 = c.list_models().unwrap();
    assert_eq!(ms1, vec!["claude-sonnet-4-5", "gemini-4-neon"]);
    let ms2 = c.list_models().unwrap();
    assert_eq!(ms2, vec!["gemini-2.5-pro", "gemini-4-carbon", "gemini-4-hydrogen"]);

    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen[0].0, "http://mock/v1internal:fetchAvailableModels");
    assert_eq!(seen[0].2, r#"{"project":"aicode-consumers"}"#);
    assert!(seen[0].1.iter().any(|(k, v)| k == "authorization" && v == "Bearer ya29.models-token"));
    assert!(seen[0].1.iter().any(|(k, v)| k == "user-agent" && v.contains("antigravity")));

    let _ = std::fs::remove_dir_all(&store.dir);
}

#[test]
fn subscription_oauth_missing_account_returns_error() {
    let store = temp_store("empty");
    let cfg = SubscriptionOAuth::new().with_store(store.clone());
    let (c, _) = sub_client(cfg, vec![]);
    let abort = AtomicBool::new(false);
    let e = c.stream(&req("", &[], &[], &abort), &mut |_| {}).err().unwrap();
    assert!(e.contains("not_signed_in") || e.contains("no active account"), "{}", e);
    let _ = std::fs::remove_dir_all(&store.dir);
}

#[test]
fn generation_configs() {
    assert_eq!(GenCfg::for_model("gemini-4-neon").to_json().to_string(), r#"{"temperature":1,"topP":0.95,"topK":64,"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"HIGH"}}"#);
    assert_eq!(GenCfg::for_model("gemini-4-neon").with_effort("low").thinking_level.as_deref(), Some("LOW"));
    assert_eq!(GenCfg::for_model("gemini-2.5-pro").to_json().to_string(), r#"{"temperature":1,"topP":0.95,"topK":64,"thinkingConfig":{"includeThoughts":true,"thinkingBudget":8192}}"#);
    assert_eq!(GenCfg::base().to_json().to_string(), r#"{"temperature":0,"topP":1}"#);
}

#[test]
fn models_list_and_retry_info() {
    let (c, _) = client(vec![(200, br#"{"models":[{"name":"models/gemini-4-neon","supportedGenerationMethods":["generateContent","countTokens"]},{"name":"models/text-embedding-004","supportedGenerationMethods":["embedContent"]}]}"#.to_vec())]);
    assert_eq!(c.list_models().unwrap(), vec!["gemini-4-neon"]);
    assert_eq!(retry_info_ms(r#"{"error":{"code":429,"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"12s"}]}}"#), Some(12000));
}

#[test]
fn translate_reads_a_real_sse_stream() {
    let abort = AtomicBool::new(false);
    let r = translate(&ok_stream()[..], &abort, &mut |_| {}).unwrap();
    assert_eq!(r.stop, Stop::End);
}

#[test]
fn images_ride_inside_the_function_response() {
    // Captured from gemini-cli (read_file on a PNG): the image is nested in functionResponse.parts.
    let im = mh_core::msg::Image { media_type: "image/png".into(), data: "iVBO".into() };
    let h = vec![
        Msg::Assistant(vec![Block::ToolCall { id: "read_file_1_0".into(), name: "read_file".into(), args: r#"{"file_path":"img.png"}"#.into() }]),
        Msg::Tool { id: "read_file_1_0".into(), content: "Binary content provided (1 item(s)).".into(), is_error: false, parts: vec![mh_core::msg::Part::Image(im)] },
    ];
    let c = wire::contents(&h);
    assert_eq!(
        c[1].to_string(),
        r#"{"parts":[{"functionResponse":{"id":"read_file_1_0","name":"read_file","response":{"output":"Binary content provided (1 item(s))."},"parts":[{"inlineData":{"data":"iVBO","mimeType":"image/png"}}]}}],"role":"user"}"#
    );
}

#[test]
fn empty_part_signature_kept_on_request() {
    let c = |parts: &str| Json::obj().with("candidates", Json::Arr(vec![Json::obj().with("content", Json::obj().with("role", "model").with("parts", Json::parse(parts).unwrap()))]));
    let chunks = [c(r#"[{"text":"Upd"}]"#), c(r#"[{"text":"ated."}]"#), c(r#"[{"text":"","thoughtSignature":"S"}]"#), Json::parse(r#"{"candidates":[{"finishReason":"STOP"}]}"#).unwrap()];
    let shape = |keep: bool| {
        let mut acc = Acc::with_stamp(1);
        acc.keep_empty_sig = keep;
        for ch in &chunks {
            acc.chunk(ch, &mut |_| {}).unwrap();
        }
        acc.finish().unwrap().blocks.iter().map(|b| format!("{:?}", b)).collect::<Vec<_>>().join(" ")
    };
    assert_eq!(shape(false), r#"Text("Updated.")"#);
    assert_eq!(shape(true), r#"Reasoning { text: "", sig: Some("S") } Text("Updated.")"#);
}
