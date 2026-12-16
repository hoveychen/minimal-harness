use crate::json::Json;
use crate::responses::{self, Model, SseParser};
use crate::transport::{Request, Response, Transport};
use crate::{cli, provider, Account, AccountStatus, AuthProvider, CoreTransport, Siwc, Store};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mh-siwc-{}-{}-{}", tag, std::process::id(), mh_core::util::rand64()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sample_account(id: &str, email: &str, account_id: Option<&str>, token: &str, expires_at: u64) -> Account {
    Account {
        id: id.into(),
        provider: AuthProvider::Codex,
        email: Some(email.into()),
        name: Some("Test User".into()),
        account_id: account_id.map(String::from),
        plan: Some("Codex Plus".into()),
        access_token: token.into(),
        refresh_token: Some("RT_OLD".into()),
        id_token: None,
        expires_at,
        scopes: vec!["openid".into(), "offline_access".into()],
        status: AccountStatus::Active,
        saved_at: 1_700_000_000,
    }
}

fn header_val<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

struct ScriptedTransport {
    seen: Arc<Mutex<Vec<Request>>>,
    replies: Mutex<VecDeque<Result<Response, String>>>,
}

impl ScriptedTransport {
    fn new(replies: Vec<Result<Response, String>>) -> (Self, Arc<Mutex<Vec<Request>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            ScriptedTransport { seen: seen.clone(), replies: Mutex::new(replies.into()) },
            seen,
        )
    }
}

impl Transport for ScriptedTransport {
    fn send(&self, req: Request) -> Result<Response, String> {
        self.seen.lock().unwrap().push(req);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra HTTP request in ScriptedTransport")
    }
}

fn fixed_clock() -> u64 {
    1_700_000_000
}

fn read_http_request(stream: &std::net::TcpStream) -> (String, Vec<(String, String)>, Vec<u8>) {
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    r.read_line(&mut req_line).unwrap();
    let mut headers = Vec::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().to_string();
            if k == "content-length" {
                content_len = v.parse().unwrap_or(0);
            }
            headers.push((k, v));
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        r.read_exact(&mut body).unwrap();
    }
    (req_line.trim().to_string(), headers, body)
}

#[test]
fn mock_server_models_and_responses_headers_and_sse() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = std::thread::spawn(move || {
        let mut captured = Vec::new();

        // 1. GET /models
        {
            let (mut s, _) = listener.accept().unwrap();
            let (line, headers, body) = read_http_request(&s);
            captured.push((line, headers, body));
            let resp_body = r#"{"models":[{"slug":"gpt-5.3-codex","display_name":"GPT-5.3 Codex","visibility":"list"},{"slug":"hidden","display_name":"Hidden","visibility":"hide"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            s.write_all(resp.as_bytes()).unwrap();
            s.flush().unwrap();
        }

        // 2. POST /responses
        {
            let (mut s, _) = listener.accept().unwrap();
            let (line, headers, body) = read_http_request(&s);
            captured.push((line, headers, body));
            let sse = concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi \"}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"codex\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi codex\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            s.write_all(resp.as_bytes()).unwrap();
            s.flush().unwrap();
        }

        captured
    });

    let dir = tmpdir("mock-server");
    let store = Store::new(&dir);
    let acct = sample_account("u1", "dev@example.com", Some("acc_live_42"), "AT_LIVE", fixed_clock() + 3600);
    store.save(&acct).unwrap();
    store.set_active("u1").unwrap();

    let mut transport = CoreTransport::default();
    transport.user_agent = "codex-test-ua/1.0".into();
    let mut siwc = Siwc::new(Box::new(transport), store).with_base_url(format!("http://127.0.0.1:{}", port));
    siwc.clock = fixed_clock;

    let models = siwc.models(None).unwrap();
    assert_eq!(
        models,
        vec![Model { slug: "gpt-5.3-codex".into(), display_name: "GPT-5.3 Codex".into() }]
    );

    let req_body = responses::request_body(
        "gpt-5.3-codex",
        Json::Arr(vec![Json::obj().with("role", "user").with("content", "hello")]),
        Some("be concise"),
        vec![("prompt_cache_key".into(), Json::from("sess-1"))],
    );
    let mut deltas = String::new();
    let done = siwc
        .stream(None, &req_body, None, &mut |ev| {
            if ev.str("type") == Some("response.output_text.delta") {
                deltas.push_str(ev.str("delta").unwrap_or(""));
            }
        })
        .unwrap();
    assert_eq!(deltas, "hi codex");
    assert_eq!(done.str("id"), Some("resp_1"));

    let captured = server.join().unwrap();
    assert_eq!(captured.len(), 2);

    fn find_h<'a>(hs: &'a [(String, String)], k: &str) -> Option<&'a str> {
        hs.iter().find(|(hk, _)| hk == k).map(|(_, v)| v.as_str())
    }

    // Verify GET /models
    assert!(captured[0].0.starts_with("GET /models "), "got {}", captured[0].0);
    assert_eq!(find_h(&captured[0].1, "authorization"), Some("Bearer AT_LIVE"));
    assert_eq!(find_h(&captured[0].1, "chatgpt-account-id"), Some("acc_live_42"));
    assert_eq!(find_h(&captured[0].1, "user-agent"), Some("codex-test-ua/1.0"));
    assert_eq!(find_h(&captured[0].1, "accept"), Some("application/json"));

    // Verify POST /responses
    assert!(captured[1].0.starts_with("POST /responses "), "got {}", captured[1].0);
    assert_eq!(find_h(&captured[1].1, "authorization"), Some("Bearer AT_LIVE"));
    assert_eq!(find_h(&captured[1].1, "chatgpt-account-id"), Some("acc_live_42"));
    assert_eq!(find_h(&captured[1].1, "user-agent"), Some("codex-test-ua/1.0"));
    assert_eq!(find_h(&captured[1].1, "content-type"), Some("application/json"));
    assert_eq!(find_h(&captured[1].1, "accept"), Some("text/event-stream"));
    let sent_body = Json::parse(std::str::from_utf8(&captured[1].2).unwrap()).unwrap();
    assert_eq!(sent_body.get("store").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(sent_body.get("stream").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(sent_body.str("prompt_cache_key"), Some("sess-1"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn auto_refreshes_expired_token_before_responses_and_models() {
    let dir = tmpdir("auto-refresh");
    let store = Store::new(&dir);
    // expires_at is within the 300s refresh margin
    let acct = sample_account("u1", "dev@example.com", Some("acc_refresh"), "AT_EXPIRED", fixed_clock() + 60);
    store.save(&acct).unwrap();
    store.set_active("u1").unwrap();

    let refresh_reply = Response::from_bytes(
        200,
        vec![("content-type".into(), "application/json".into())],
        r#"{"access_token":"AT_FRESH","refresh_token":"RT_NEW","expires_in":3600}"#.as_bytes(),
    );
    let responses_reply = Response::from_bytes(
        200,
        vec![("content-type".into(), "text/event-stream".into())],
        b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_ok\"}}\n\n".as_slice(),
    );
    let models_reply = Response::from_bytes(
        200,
        vec![("content-type".into(), "application/json".into())],
        r#"{"data":[{"id":"gpt-5.3-codex"}]}"#.as_bytes(),
    );

    let (t, seen) = ScriptedTransport::new(vec![Ok(refresh_reply), Ok(responses_reply), Ok(models_reply)]);
    let mut siwc = Siwc::new(Box::new(t), store.clone());
    siwc.clock = fixed_clock;

    let body = responses::request_body("gpt-5.3-codex", Json::Arr(vec![]), None, vec![]);
    let done = siwc.stream(None, &body, None, &mut |_| {}).unwrap();
    assert_eq!(done.str("id"), Some("r_ok"));

    // Second call should reuse the persisted refreshed token without refreshing again.
    let models = siwc.models(None).unwrap();
    assert_eq!(models, vec![Model { slug: "gpt-5.3-codex".into(), display_name: "gpt-5.3-codex".into() }]);

    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 3);

    // 1. Codex JSON refresh to auth.openai.com/oauth/token
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].url, mh_auth::codex::TOKEN_URL);
    assert_eq!(header_val(&reqs[0], "content-type"), Some("application/json"));
    let refresh_req_json = Json::parse(std::str::from_utf8(&reqs[0].body).unwrap()).unwrap();
    assert_eq!(refresh_req_json.str("client_id"), Some(mh_auth::codex::CLIENT_ID));
    assert_eq!(refresh_req_json.str("grant_type"), Some("refresh_token"));
    assert_eq!(refresh_req_json.str("refresh_token"), Some("RT_OLD"));

    // 2. POST https://chatgpt.com/backend-api/codex/responses with fresh token
    assert_eq!(reqs[1].url, responses::RESPONSES_URL);
    assert_eq!(header_val(&reqs[1], "authorization"), Some("Bearer AT_FRESH"));
    assert_eq!(header_val(&reqs[1], "chatgpt-account-id"), Some("acc_refresh"));

    // 3. GET https://chatgpt.com/backend-api/codex/models with fresh token
    assert_eq!(reqs[2].url, responses::MODELS_URL);
    assert_eq!(header_val(&reqs[2], "authorization"), Some("Bearer AT_FRESH"));
    assert_eq!(header_val(&reqs[2], "chatgpt-account-id"), Some("acc_refresh"));

    // Disk state updated
    let saved = store.load("u1").unwrap().unwrap();
    assert_eq!(saved.access_token, "AT_FRESH");
    assert_eq!(saved.refresh_token.as_deref(), Some("RT_NEW"));
    assert_eq!(saved.expires_at, fixed_clock() + 3600);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn omits_chatgpt_account_id_when_absent_and_supports_selectors() {
    let dir = tmpdir("selectors");
    let store = Store::new(&dir);
    let a1 = sample_account("user_1", "one@example.com", None, "AT_1", fixed_clock() + 3600);
    let a2 = sample_account("user_2", "two@example.com", Some("org_acc_2"), "AT_2", fixed_clock() + 3600);
    store.save(&a1).unwrap();
    store.save(&a2).unwrap();
    store.set_active("user_1").unwrap();

    let (t, seen) = ScriptedTransport::new(vec![
        Ok(Response::from_bytes(200, vec![], r#"{"models":[{"slug":"m1","display_name":"M1"}]}"#.as_bytes())),
        Ok(Response::from_bytes(200, vec![], r#"{"models":[{"slug":"m2","display_name":"M2"}]}"#.as_bytes())),
        Ok(Response::from_bytes(200, vec![], r#"{"models":[{"slug":"m2","display_name":"M2"}]}"#.as_bytes())),
    ]);
    let mut siwc = Siwc::new(Box::new(t), store);
    siwc.clock = fixed_clock;

    // Active account (no account_id)
    assert_eq!(siwc.models(None).unwrap()[0].slug, "m1");
    // By email (case-insensitive)
    assert_eq!(siwc.models(Some("TWO@EXAMPLE.COM")).unwrap()[0].slug, "m2");
    // By chatgpt_account_id
    assert_eq!(siwc.models(Some("org_acc_2")).unwrap()[0].slug, "m2");

    let reqs = seen.lock().unwrap();
    assert_eq!(header_val(&reqs[0], "authorization"), Some("Bearer AT_1"));
    assert_eq!(header_val(&reqs[0], "chatgpt-account-id"), None);
    assert_eq!(header_val(&reqs[1], "authorization"), Some("Bearer AT_2"));
    assert_eq!(header_val(&reqs[1], "chatgpt-account-id"), Some("org_acc_2"));
    assert_eq!(header_val(&reqs[2], "authorization"), Some("Bearer AT_2"));
    assert_eq!(header_val(&reqs[2], "chatgpt-account-id"), Some("org_acc_2"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn permanent_refresh_failure_marks_needs_reauth() {
    let dir = tmpdir("perm-fail");
    let store = Store::new(&dir);
    let acct = sample_account("u1", "dev@example.com", Some("acc_1"), "AT_OLD", fixed_clock() + 10);
    store.save(&acct).unwrap();
    store.set_active("u1").unwrap();

    let (t, _) = ScriptedTransport::new(vec![Ok(Response::from_bytes(
        401,
        vec![("content-type".into(), "application/json".into())],
        r#"{"error":{"code":"refresh_token_reused","message":"Refresh token has already been used"}}"#.as_bytes(),
    ))]);
    let mut siwc = Siwc::new(Box::new(t), store.clone());
    siwc.clock = fixed_clock;

    let err = siwc.models(None).unwrap_err();
    assert!(err.is_terminal_refresh(), "expected terminal refresh error, got {:?}", err);
    assert!(provider::describe(&err).contains("login"));

    let saved = store.load("u1").unwrap().unwrap();
    assert_eq!(saved.status, AccountStatus::NeedsReauth);
    assert!(saved.access_token.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_models_handles_both_schemas_and_visibility() {
    let codex_json = Json::parse(
        r#"{"models":[
            {"slug":"gpt-5.3-codex","display_name":"GPT-5.3 Codex","visibility":"list"},
            {"slug":"internal","display_name":"Internal","visibility":"hide"},
            {"slug":"gpt-5.2","name":"GPT-5.2"}
        ]}"#,
    )
    .unwrap();
    let ms = responses::parse_models(&codex_json).unwrap();
    assert_eq!(
        ms,
        vec![
            Model { slug: "gpt-5.3-codex".into(), display_name: "GPT-5.3 Codex".into() },
            Model { slug: "gpt-5.2".into(), display_name: "GPT-5.2".into() },
        ]
    );

    let data_json = Json::parse(r#"{"data":[{"id":"gpt-5.3-codex"},{"id":"o3"}]}"#).unwrap();
    let ms2 = responses::parse_models(&data_json).unwrap();
    assert_eq!(
        ms2,
        vec![
            Model { slug: "gpt-5.3-codex".into(), display_name: "gpt-5.3-codex".into() },
            Model { slug: "o3".into(), display_name: "o3".into() },
        ]
    );
}

#[test]
fn sse_parser_and_stream_errors() {
    let mut p = SseParser::default();
    let mut evs = Vec::new();
    p.feed(b": keepalive\r\nevent: msg\r\ndata: line1\rdata: line2\r\n\r\n", &mut evs);
    p.finish(&mut evs);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].event.as_deref(), Some("msg"));
    assert_eq!(evs[0].data, "line1\nline2");

    // response.failed
    let failed = b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}}}\n\n";
    let err = responses::consume_stream(&mut &failed[..], None, &mut |_| {}).unwrap_err();
    assert_eq!(err.code, "rate_limit_exceeded");

    // abort
    let abort = AtomicBool::new(true);
    let err = responses::consume_stream(&mut &b"data: {}\n\n"[..], Some(&abort), &mut |_| {}).unwrap_err();
    assert_eq!(err.code, "aborted");
}

#[test]
fn cli_run_with_delegates_auth_and_lists_models() {
    let dir = tmpdir("cli");
    let store = Store::new(&dir);
    let acct = sample_account("u1", "dev@example.com", Some("acc_cli"), "AT_CLI", fixed_clock() + 3600);
    store.save(&acct).unwrap();
    store.set_active("u1").unwrap();

    let (t, _) = ScriptedTransport::new(vec![Ok(Response::from_bytes(
        200,
        vec![],
        r#"{"models":[{"slug":"gpt-5.3-codex","display_name":"GPT-5.3 Codex"}]}"#.as_bytes(),
    ))]);
    let mut siwc = Siwc::new(Box::new(t), store.clone());
    siwc.clock = fixed_clock;

    assert_eq!(cli::run_with(&["accounts".into()], &siwc), 0);
    assert_eq!(cli::run_with(&["models".into()], &siwc), 0);
    assert_eq!(cli::run_with(&["logout".into()], &siwc), 0);
    assert!(store.list().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
