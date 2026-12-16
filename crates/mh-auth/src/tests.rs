use crate::crypto::b64url;
use crate::store::{Account, AccountStatus, Provider, Store};
use crate::transport::{parse_query, query_get, Request, Response, Transport};
use crate::{agy, claude, cli, codex, fresh_account_in, refresh_account_in, REFRESH_MARGIN_SECS};
use mh_core::json::Json;
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct MockTransport {
    requests: Mutex<Vec<Request>>,
    responses: Mutex<VecDeque<Result<(u16, String), String>>>,
}

impl MockTransport {
    fn new(resps: Vec<Result<(u16, &str), &str>>) -> MockTransport {
        MockTransport {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(
                resps
                    .into_iter()
                    .map(|r| match r {
                        Ok((st, b)) => Ok((st, b.to_string())),
                        Err(e) => Err(e.to_string()),
                    })
                    .collect(),
            ),
        }
    }

    fn take_requests(&self) -> Vec<Request> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    fn req_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Transport for MockTransport {
    fn send(&self, req: Request) -> Result<Response, String> {
        self.requests.lock().unwrap().push(req);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected mock request".into()))?;
        Ok(Response::from_bytes(
            next.0,
            vec![("content-type".into(), "application/json".into())],
            next.1.into_bytes(),
        ))
    }
}

fn header_val<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn make_jwt(payload: &Json) -> String {
    let h = b64url(b"{\"alg\":\"RS256\",\"typ\":\"JWT\"}");
    let p = b64url(payload.to_string().as_bytes());
    format!("{}.{}.sig", h, p)
}

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mh-auth-test-{}-{}", tag, crate::crypto::random_token().unwrap()));
    fs::create_dir_all(&d).unwrap();
    d
}

// ---------------------------------------------------------------- 1. Authorize URLs

#[test]
fn authorize_urls_match_specs() {
    // Claude
    let cu = claude::authorize_url("CHAL_C", "STATE_C");
    let (base, q) = cu.split_once('?').unwrap();
    assert_eq!(base, claude::AUTHORIZE_URL);
    let cp = parse_query(q);
    assert_eq!(query_get(&cp, "client_id"), Some(claude::CLIENT_ID));
    assert_eq!(query_get(&cp, "redirect_uri"), Some(claude::REDIRECT_URI));
    assert_eq!(query_get(&cp, "code_challenge"), Some("CHAL_C"));
    assert_eq!(query_get(&cp, "code_challenge_method"), Some("S256"));
    assert_eq!(query_get(&cp, "state"), Some("STATE_C"));
    assert_eq!(query_get(&cp, "scope"), Some(claude::SCOPES));
    assert_eq!(query_get(&cp, "response_type"), Some("code"));

    // Codex
    let ou = codex::authorize_url("CHAL_O", "STATE_O");
    let (base, q) = ou.split_once('?').unwrap();
    assert_eq!(base, codex::AUTHORIZE_URL);
    let op = parse_query(q);
    assert_eq!(query_get(&op, "client_id"), Some(codex::CLIENT_ID));
    assert_eq!(query_get(&op, "redirect_uri"), Some(codex::REDIRECT_URI));
    assert_eq!(query_get(&op, "scope"), Some(codex::SCOPES));
    assert_eq!(query_get(&op, "code_challenge"), Some("CHAL_O"));
    assert_eq!(query_get(&op, "code_challenge_method"), Some("S256"));
    assert_eq!(query_get(&op, "id_token_add_organizations"), Some("true"));
    assert_eq!(query_get(&op, "codex_cli_simplified_flow"), Some("true"));
    assert_eq!(query_get(&op, "state"), Some("STATE_O"));
    assert_eq!(query_get(&op, "response_type"), Some("code"));

    // AGY
    let au = agy::authorize_url("CHAL_A", "STATE_A");
    let (base, q) = au.split_once('?').unwrap();
    assert_eq!(base, agy::AUTHORIZE_URL);
    let ap = parse_query(q);
    assert_eq!(query_get(&ap, "client_id"), Some(agy::CLIENT_ID));
    assert_eq!(query_get(&ap, "redirect_uri"), Some(agy::REDIRECT_URI));
    assert_eq!(query_get(&ap, "response_type"), Some("code"));
    assert_eq!(query_get(&ap, "access_type"), Some("offline"));
    assert_eq!(query_get(&ap, "prompt"), Some("consent"));
    assert_eq!(query_get(&ap, "code_challenge"), Some("CHAL_A"));
    assert_eq!(query_get(&ap, "code_challenge_method"), Some("S256"));
    assert_eq!(query_get(&ap, "state"), Some("STATE_A"));
    let scopes: Vec<&str> = query_get(&ap, "scope").unwrap().split_whitespace().collect();
    assert_eq!(scopes.len(), 9);
    assert!(scopes.contains(&"https://www.googleapis.com/auth/aicode"));
}

// ---------------------------------------------------------------- 2. Callback & manual paste parsing

#[test]
fn paste_parsing_all_providers() {
    // Claude: code#state
    assert_eq!(claude::verify_pasted_code("  abc123#st1  ", "st1").unwrap(), ("abc123".into(), "st1".into()));
    assert_eq!(claude::verify_pasted_code("abc123#wrong", "st1").unwrap_err().code, "state_mismatch");
    assert!(claude::parse_pasted_code("missing-hash").is_err());

    // Codex: full URL, bare query, code#state, error
    assert_eq!(
        codex::verify_pasted_code("http://localhost:1455/auth/callback?code=c1&state=s1", "s1").unwrap(),
        "c1"
    );
    assert_eq!(codex::verify_pasted_code("code=c2&state=s2", "s2").unwrap(), "c2");
    assert_eq!(codex::verify_pasted_code("c3#s3", "s3").unwrap(), "c3");
    assert_eq!(codex::verify_pasted_code("c3#bad", "s3").unwrap_err().code, "state_mismatch");
    assert_eq!(
        codex::parse_pasted_code("http://localhost:1455/auth/callback?error=access_denied").unwrap_err().code,
        "access_denied"
    );

    // AGY: bare code, full URL, bare query, invalid
    assert_eq!(agy::verify_pasted_code("4/0AeanS0xyz", "s1").unwrap(), "4/0AeanS0xyz");
    assert_eq!(
        agy::verify_pasted_code("https://antigravity.google/oauth-callback?code=4/0Aurl&state=s1", "s1").unwrap(),
        "4/0Aurl"
    );
    assert_eq!(agy::verify_pasted_code("code=4/0Aq&state=s1", "s1").unwrap(), "4/0Aq");
    assert_eq!(agy::verify_pasted_code("code=4/0Aq&state=wrong", "s1").unwrap_err().code, "state_mismatch");
    assert!(agy::parse_pasted_code("https://antigravity.google/oauth-callback").is_err());
    assert!(agy::parse_pasted_code("not a valid code").is_err());
}

#[test]
fn codex_localhost_callback_server_receives_code() {
    let srv = codex::CallbackServer::bind_port(0).unwrap();
    let port = srv.port;
    let handle = std::thread::spawn(move || srv.wait("expected-state", Duration::from_secs(5)));

    // First send a mismatched state -> server responds 400 and keeps waiting.
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "GET /auth/callback?code=wrong&state=other HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
            port
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 400"));
    }

    // Then send the valid callback -> 200 OK and returns code.
    {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "GET /auth/callback?code=codex-code-99&state=expected-state HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
            port
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"));
    }

    assert_eq!(handle.join().unwrap().unwrap(), "codex-code-99");
}

// ---------------------------------------------------------------- 3. Claude OAuth mock flow

#[test]
fn claude_login_refresh_rotation_and_invalid_grant() {
    let attempt = claude::Attempt::new().unwrap();
    let pasted = format!("auth-code-1#{}", attempt.state);

    let tok_resp = r#"{"access_token":"sk-ant-oat01-a1","refresh_token":"sk-ant-ort01-r1","expires_in":3600,"token_type":"Bearer","scope":"user:profile user:inference"}"#;
    let prof_resp = r#"{"account":{"uuid":"acct-uuid-1","email":"c@example.com","full_name":"Claude User","has_claude_max":true},"organization":{"name":"Personal","organization_type":"claude_max","rate_limit_tier":"default_claude_max_5x"}}"#;
    let rot_resp = r#"{"access_token":"sk-ant-oat01-a2","refresh_token":"sk-ant-ort01-r2","expires_in":7200}"#;
    let dead_resp = r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#;

    let t = MockTransport::new(vec![
        Ok((200, tok_resp)),
        Ok((200, prof_resp)),
        Ok((200, rot_resp)),
        Ok((400, dead_resp)),
    ]);

    let mut acct = claude::complete_login(&t, &attempt, &pasted, 1000).unwrap();
    assert_eq!(acct.id, "acct-uuid-1");
    assert_eq!(acct.account_id.as_deref(), Some("acct-uuid-1"));
    assert_eq!(acct.email.as_deref(), Some("c@example.com"));
    assert_eq!(acct.name.as_deref(), Some("Claude User"));
    assert_eq!(acct.plan.as_deref(), Some("Claude Max 5x"));
    assert_eq!(acct.access_token, "sk-ant-oat01-a1");
    assert_eq!(acct.refresh_token.as_deref(), Some("sk-ant-ort01-r1"));
    assert_eq!(acct.expires_at, 4600);

    // Refresh rotates refresh_token
    claude::refresh_account(&t, &mut acct, 4500).unwrap();
    assert_eq!(acct.access_token, "sk-ant-oat01-a2");
    assert_eq!(acct.refresh_token.as_deref(), Some("sk-ant-ort01-r2"));
    assert_eq!(acct.expires_at, 11700);

    // invalid_grant -> permanent error
    let err = claude::refresh_account(&t, &mut acct, 11600).unwrap_err();
    assert!(err.is_permanent());
    assert_eq!(err.code, "invalid_grant");

    // Verify request shapes
    let reqs = t.take_requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0].url, claude::TOKEN_URL);
    assert_eq!(header_val(&reqs[0], "content-type"), Some("application/json"));
    let j0 = Json::parse(&String::from_utf8_lossy(&reqs[0].body)).unwrap();
    assert_eq!(j0.str("grant_type"), Some("authorization_code"));
    assert_eq!(j0.str("code_verifier"), Some(attempt.pkce.verifier.as_str()));

    assert_eq!(reqs[1].url, claude::PROFILE_URL);
    assert_eq!(header_val(&reqs[1], "anthropic-beta"), Some(claude::ANTHROPIC_BETA));
    assert_eq!(header_val(&reqs[1], "authorization"), Some("Bearer sk-ant-oat01-a1"));

    assert_eq!(header_val(&reqs[2], "content-type"), Some("application/json"));
    let j2 = Json::parse(&String::from_utf8_lossy(&reqs[2].body)).unwrap();
    assert_eq!(j2.str("grant_type"), Some("refresh_token"));
    assert_eq!(j2.str("refresh_token"), Some("sk-ant-ort01-r1"));
}

#[test]
fn claude_profile_failure_errors_explicitly() {
    let attempt = claude::Attempt::new().unwrap();
    let pasted = format!("code#{}", attempt.state);
    let t = MockTransport::new(vec![
        Ok((200, r#"{"access_token":"at","refresh_token":"rt","expires_in":3600}"#)),
        Ok((403, r#"{"type":"error","error":{"type":"permission_error","message":"disabled"}}"#)),
    ]);
    let err = claude::complete_login(&t, &attempt, &pasted, 1000).unwrap_err();
    assert_eq!(err.code, "org_disabled");
    assert_eq!(err.status, Some(403));
}

// ---------------------------------------------------------------- 4. Codex OAuth mock flow

#[test]
fn codex_login_refresh_and_permanent_errors() {
    let id_jwt = make_jwt(
        &Json::obj()
            .with("email", "dev@openai-user.com")
            .with("name", "Dev User")
            .with("sub", "auth0|dev")
            .with("exp", 5000u64)
            .with(
                crate::jwt::OPENAI_AUTH_NAMESPACE,
                Json::obj()
                    .with("chatgpt_account_id", "ws-acct-777")
                    .with("chatgpt_plan_type", "pro")
                    .with("chatgpt_user_id", "user-u777"),
            ),
    );
    let access_jwt_1 = make_jwt(&Json::obj().with("exp", 4600u64));
    let access_jwt_2 = make_jwt(&Json::obj().with("exp", 9000u64));

    let exch_resp = Json::obj()
        .with("id_token", id_jwt.as_str())
        .with("access_token", access_jwt_1.as_str())
        .with("refresh_token", "rt-codex-1")
        .to_string();
    let refr_resp = Json::obj()
        .with("access_token", access_jwt_2.as_str())
        .with("refresh_token", "rt-codex-2")
        .to_string();

    let t = MockTransport::new(vec![
        Ok((200, &exch_resp)),
        Ok((200, &refr_resp)),
        Ok((401, r#"{"error":"unauthorized"}"#)),
        Ok((400, r#"{"error":{"code":"refresh_token_reused","message":"already used"}}"#)),
    ]);

    let mut acct = codex::complete_login(&t, "verifier-x", "code-x", 1000).unwrap();
    assert_eq!(acct.id, "user-u777");
    assert_eq!(acct.account_id.as_deref(), Some("ws-acct-777"));
    assert_eq!(acct.email.as_deref(), Some("dev@openai-user.com"));
    assert_eq!(acct.plan.as_deref(), Some("Codex Pro"));
    assert_eq!(acct.expires_at, 4600);

    codex::refresh_account(&t, &mut acct, 4500).unwrap();
    assert_eq!(acct.access_token, access_jwt_2);
    assert_eq!(acct.refresh_token.as_deref(), Some("rt-codex-2"));
    assert_eq!(acct.expires_at, 9000);

    // HTTP 401 -> permanent
    let e401 = codex::refresh_account(&t, &mut acct, 8900).unwrap_err();
    assert!(e401.is_permanent());
    assert_eq!(e401.status, Some(401));

    // body contains refresh_token_ -> permanent
    let e_reused = codex::refresh_account(&t, &mut acct, 8900).unwrap_err();
    assert!(e_reused.is_permanent());

    let reqs = t.take_requests();
    assert_eq!(header_val(&reqs[0], "content-type"), Some("application/x-www-form-urlencoded"));
    let form_pairs = parse_query(&String::from_utf8_lossy(&reqs[0].body));
    assert_eq!(query_get(&form_pairs, "grant_type"), Some("authorization_code"));
    assert_eq!(query_get(&form_pairs, "client_id"), Some(codex::CLIENT_ID));
    assert_eq!(query_get(&form_pairs, "redirect_uri"), Some(codex::REDIRECT_URI));

    assert_eq!(header_val(&reqs[1], "content-type"), Some("application/json"));
    let j1 = Json::parse(&String::from_utf8_lossy(&reqs[1].body)).unwrap();
    assert_eq!(j1.str("grant_type"), Some("refresh_token"));
    assert_eq!(j1.str("client_id"), Some(codex::CLIENT_ID));
}

// ---------------------------------------------------------------- 5. AGY OAuth mock flow

#[test]
fn agy_login_userinfo_fallback_non_rotating_refresh_and_invalid_grant() {
    // Case A: id_token has email -> no userinfo call needed
    let attempt = agy::Attempt::new().unwrap();
    let id_jwt = make_jwt(&Json::obj().with("email", "AgyUser@gmail.com").with("name", "Agy User"));
    let exch_with_idt = Json::obj()
        .with("access_token", "ya29.at1")
        .with("refresh_token", "1//rt-fixed")
        .with("id_token", id_jwt.as_str())
        .with("expires_in", 3599u64)
        .to_string();
    let refr_no_rt = r#"{"access_token":"ya29.at2","expires_in":3600,"token_type":"Bearer"}"#;
    let dead = r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#;

    let t = MockTransport::new(vec![
        Ok((200, &exch_with_idt)),
        Ok((200, refr_no_rt)),
        Ok((400, dead)),
    ]);

    let mut acct = agy::complete_login(&t, &attempt, "4/0Abarecode", 2000).unwrap();
    assert_eq!(acct.id, "agyuser@gmail.com");
    assert_eq!(acct.email.as_deref(), Some("AgyUser@gmail.com"));
    assert_eq!(acct.plan.as_deref(), Some("Antigravity"));
    assert_eq!(acct.refresh_token.as_deref(), Some("1//rt-fixed"));
    assert_eq!(acct.expires_at, 5599);

    // Refresh preserves old refresh_token
    agy::refresh_account(&t, &mut acct, 5500).unwrap();
    assert_eq!(acct.access_token, "ya29.at2");
    assert_eq!(acct.refresh_token.as_deref(), Some("1//rt-fixed"));
    assert_eq!(acct.expires_at, 9100);

    // invalid_grant -> permanent
    let err = agy::refresh_account(&t, &mut acct, 9000).unwrap_err();
    assert!(err.is_permanent());
    assert_eq!(err.code, "invalid_grant");

    let reqs = t.take_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(header_val(&reqs[0], "content-type"), Some("application/x-www-form-urlencoded"));
    let f0 = parse_query(&String::from_utf8_lossy(&reqs[0].body));
    assert_eq!(query_get(&f0, "client_secret"), Some(agy::CLIENT_SECRET));
    let f1 = parse_query(&String::from_utf8_lossy(&reqs[1].body));
    assert_eq!(query_get(&f1, "client_secret"), Some(agy::CLIENT_SECRET));
    assert_eq!(query_get(&f1, "refresh_token"), Some("1//rt-fixed"));

    // Case B: no id_token -> fallback to /v1/userinfo
    let t2 = MockTransport::new(vec![
        Ok((200, r#"{"access_token":"ya29.at3","refresh_token":"1//rt2","expires_in":3600}"#)),
        Ok((200, r#"{"email":"fallback@gmail.com","name":"Fallback"}"#)),
    ]);
    let acct2 = agy::complete_login(&t2, &attempt, "4/0Acode2", 3000).unwrap();
    assert_eq!(acct2.id, "fallback@gmail.com");
    assert_eq!(acct2.email.as_deref(), Some("fallback@gmail.com"));
    assert_eq!(acct2.name.as_deref(), Some("Fallback"));
    let reqs2 = t2.take_requests();
    assert_eq!(reqs2[1].url, agy::USERINFO_URL);
    assert_eq!(header_val(&reqs2[1], "authorization"), Some("Bearer ya29.at3"));
}

// ---------------------------------------------------------------- 6. Store + locked fresh_account & race

#[test]
fn fresh_account_locking_re_read_and_needs_reauth() {
    let dir = tmpdir("fresh");
    let st = Store::new(&dir);

    let initial = Account {
        id: "claude-1".into(),
        provider: Provider::Claude,
        email: Some("c@example.com".into()),
        name: None,
        account_id: Some("claude-1".into()),
        plan: Some("Claude Pro".into()),
        access_token: "at-old".into(),
        refresh_token: Some("rt-1".into()),
        id_token: None,
        expires_at: 2000,
        scopes: vec![],
        status: AccountStatus::Active,
        saved_at: 1000,
    };
    st.save(&initial).unwrap();
    st.set_active("claude-1").unwrap();

    // 1. Not near expiry (now=1500, expires_at=2000, margin=300 -> 500s left): no HTTP call
    let t0 = MockTransport::new(vec![]);
    let a = fresh_account_in(&st, Provider::Claude, None, &t0, || 1500).unwrap();
    assert_eq!(a.access_token, "at-old");
    assert_eq!(t0.req_count(), 0);

    // 2. Within margin (now=1700, 300s left <= REFRESH_MARGIN_SECS): refreshes & persists rotated token
    assert_eq!(2000 - 1700, REFRESH_MARGIN_SECS);
    let t1 = MockTransport::new(vec![Ok((
        200,
        r#"{"access_token":"at-new","refresh_token":"rt-2","expires_in":3600}"#,
    ))]);
    let a = fresh_account_in(&st, Provider::Claude, None, &t1, || 1700).unwrap();
    assert_eq!(a.access_token, "at-new");
    assert_eq!(a.refresh_token.as_deref(), Some("rt-2"));
    assert_eq!(a.expires_at, 5300);
    let persisted = st.load("claude-1").unwrap().unwrap();
    assert_eq!(persisted.access_token, "at-new");
    assert_eq!(persisted.refresh_token.as_deref(), Some("rt-2"));

    // 3. Concurrent race: hold lock, spawn fresh_account_in while expired, update disk before releasing lock.
    let mut expired = persisted.clone();
    expired.expires_at = 2000;
    st.save(&expired).unwrap();

    let lock = st.lock("claude-1").unwrap();
    let st_bg = st.clone();
    let t_race = Arc::new(MockTransport::new(vec![]));
    let t_bg = Arc::clone(&t_race);
    let waiter = std::thread::spawn(move || fresh_account_in(&st_bg, Provider::Claude, None, &*t_bg, || 1900));

    // Give waiter time to block on lock, then simulate another process finishing refresh.
    std::thread::sleep(Duration::from_millis(80));
    let mut refreshed_by_peer = expired.clone();
    refreshed_by_peer.access_token = "at-from-peer".into();
    refreshed_by_peer.refresh_token = Some("rt-from-peer".into());
    refreshed_by_peer.expires_at = 9999;
    st.save(&refreshed_by_peer).unwrap();
    drop(lock);

    let got = waiter.join().unwrap().unwrap();
    assert_eq!(got.access_token, "at-from-peer");
    assert_eq!(t_race.req_count(), 0, "must re-read after lock and skip redundant refresh");

    // 4. Transient 500 error keeps account active
    let t_500 = MockTransport::new(vec![Ok((500, "internal error"))]);
    let e500 = refresh_account_in(&st, Provider::Claude, None, &t_500, || 9900).unwrap_err();
    assert!(!e500.is_permanent());
    assert_eq!(st.load("claude-1").unwrap().unwrap().status, AccountStatus::Active);

    // 5. Permanent invalid_grant marks account needs_reauth on disk
    let t_dead = MockTransport::new(vec![Ok((400, r#"{"error":"invalid_grant"}"#))]);
    let e_dead = refresh_account_in(&st, Provider::Claude, None, &t_dead, || 9900).unwrap_err();
    assert!(e_dead.is_permanent());
    let marked = st.load("claude-1").unwrap().unwrap();
    assert_eq!(marked.status, AccountStatus::NeedsReauth);
    assert!(marked.access_token.is_empty());
    assert!(marked.refresh_token.is_none());

    // Subsequent fresh_account_in fails immediately without network call
    let t_none = MockTransport::new(vec![]);
    let e_reauth = fresh_account_in(&st, Provider::Claude, None, &t_none, || 9901).unwrap_err();
    assert_eq!(e_reauth.code, "needs_reauth");
    assert_eq!(t_none.req_count(), 0);

    fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------- 7. CLI helpers

#[test]
fn cli_accounts_switch_and_logout() {
    let dir = tmpdir("cli");
    let st = Store::new(&dir);
    let make = |id: &str, email: &str| Account {
        id: id.into(),
        provider: Provider::Agy,
        email: Some(email.into()),
        name: None,
        account_id: None,
        plan: Some("Antigravity".into()),
        access_token: "at".into(),
        refresh_token: Some("rt".into()),
        id_token: None,
        expires_at: 9999,
        scopes: vec![],
        status: AccountStatus::Active,
        saved_at: 1000,
    };
    st.save(&make("a1@gmail.com", "a1@gmail.com")).unwrap();
    st.save(&make("a2@gmail.com", "a2@gmail.com")).unwrap();
    st.set_active("a1@gmail.com").unwrap();

    cli::accounts_cmd(&st, Some("a2@gmail.com")).unwrap();
    assert_eq!(st.active().as_deref(), Some("a2@gmail.com"));

    cli::logout_cmd(&st, None).unwrap();
    assert!(st.load("a2@gmail.com").unwrap().is_none());
    assert!(st.active().is_none());
    assert_eq!(st.list().unwrap().len(), 1);

    fs::remove_dir_all(&dir).unwrap();
}
