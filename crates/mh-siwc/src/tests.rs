//! Flow tests with a mock transport and a test-only RSA key (tests/testkey.json, generated with
//! `openssl genpkey`; its `openssl_jwt` was signed by `openssl dgst -sha256 -sign`, an
//! independent implementation, to check interop of the RS256 verifier).

use crate::crypto::{b64url, b64url_decode, modexp, sha256};
use crate::json::Json;
use crate::oauth::{self, Attempt, CallbackCheck, Hints};
use crate::responses::{self, SseEvent, SseParser};
use crate::transport::{parse_query, Request, Response, Transport};
use crate::{jwt, store::Profile, LoginOpts, Siwc, Store};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------- fixtures

struct Key {
    n: Vec<u8>,
    e: Vec<u8>,
    d: Vec<u8>,
    openssl_jwt: String,
}

fn key() -> Key {
    let j = Json::parse(include_str!("../tests/testkey.json")).unwrap();
    let b = |k: &str| b64url_decode(j.str(k).unwrap()).unwrap();
    Key { n: b("n"), e: b("e"), d: b("d"), openssl_jwt: j.str("openssl_jwt").unwrap().into() }
}

fn jwks_json(k: &Key) -> String {
    Json::obj()
        .with(
            "keys",
            Json::Arr(vec![Json::obj()
                .with("kty", "RSA")
                .with("use", "sig")
                .with("alg", "RS256")
                .with("kid", "test-kid")
                .with("n", b64url(&k.n))
                .with("e", b64url(&k.e))]),
        )
        .to_string()
}

/// Sign `claims` as an RS256 JWT with the test key (private exponent).
fn sign(k: &Key, claims: &Json) -> String {
    let h = b64url(br#"{"alg":"RS256","kid":"test-kid","typ":"JWT"}"#);
    let p = b64url(claims.to_string().as_bytes());
    let si = format!("{}.{}", h, p);
    let prefix = [0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20];
    let len = k.n.len();
    let mut em = vec![0xffu8; len];
    em[0] = 0;
    em[1] = 1;
    em[len - 52] = 0;
    em[len - 51..len - 32].copy_from_slice(&prefix);
    em[len - 32..].copy_from_slice(&sha256(si.as_bytes()));
    let sig = modexp(&em, &k.n, &k.d).unwrap();
    format!("{}.{}", si, b64url(&sig))
}

fn claims(aud: &str, sub: &str, nonce: Option<&str>, now: u64) -> Json {
    let mut c = Json::obj()
        .with("iss", jwt::ISSUER)
        .with("aud", aud)
        .with("sub", sub)
        .with("email", "me@example.com")
        .with("iat", now)
        .with("exp", now + 3600);
    if let Some(n) = nonce {
        c.set("nonce", n);
    }
    c
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("mh-siwc-{}-{}", tag, crate::crypto::random_token().unwrap()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

// ---------------------------------------------------------------- mock transport

type Handler = dyn Fn(&Request) -> Result<(u16, &'static str, String), String> + Send + Sync;

#[derive(Clone)]
struct Mock {
    log: Arc<Mutex<Vec<(String, String, String)>>>,
    h: Arc<Handler>,
}

impl Mock {
    fn new(h: impl Fn(&Request) -> Result<(u16, &'static str, String), String> + Send + Sync + 'static) -> Mock {
        Mock { log: Arc::default(), h: Arc::new(h) }
    }
    fn calls(&self) -> Vec<(String, String, String)> {
        self.log.lock().unwrap().clone()
    }
}

impl Transport for Mock {
    fn send(&self, req: Request) -> Result<Response, String> {
        self.log.lock().unwrap().push((req.method.into(), req.url.clone(), String::from_utf8_lossy(&req.body).into()));
        let (status, ct, body) = (self.h)(&req)?;
        Ok(Response {
            status,
            headers: vec![("content-type".into(), ct.into())],
            body: Box::new(std::io::Cursor::new(body.into_bytes())),
        })
    }
}

fn discovery() -> String {
    Json::obj()
        .with("issuer", jwt::ISSUER)
        .with("authorization_endpoint", oauth::AUTHORIZE_URL)
        .with("token_endpoint", oauth::TOKEN_URL)
        .with("jwks_uri", "https://auth.openai.com/.well-known/jwks.json")
        .with("revocation_endpoint", "https://auth.openai.com/api/accounts/oauth/revoke")
        .to_string()
}

fn form_of(body: &str) -> Vec<(String, String)> {
    parse_query(body)
}
fn get<'a>(q: &'a [(String, String)], k: &str) -> Option<&'a str> {
    q.iter().find(|e| e.0 == k).map(|e| e.1.as_str())
}

// ---------------------------------------------------------------- PKCE / authorize URL

#[test]
fn pkce_rfc7636_vector() {
    assert_eq!(oauth::pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    let p = oauth::Pkce::new().unwrap();
    assert_eq!(p.verifier.len(), 43);
    assert_eq!(p.challenge, oauth::pkce_challenge(&p.verifier));
}

#[test]
fn authorize_url_new_registration() {
    let a = Attempt::new(1455, None, "urn:uuid:11111111-2222-4333-8444-555555555555".into()).unwrap();
    let url = oauth::authorize_url(&a, &Hints { id_token_hint: Some("ignored"), login_hint: Some("x@y"), reconsent: false });
    let (base, q) = url.split_once('?').unwrap();
    assert_eq!(base, "https://auth.openai.com/api/accounts/authorize");
    let q = parse_query(q);
    assert_eq!(get(&q, "client_id"), Some("dynamic_agent_client"));
    assert_eq!(get(&q, "agent_name_hint"), Some("minimal-harness"));
    assert_eq!(get(&q, "ext_agent_host_id"), Some("urn:uuid:11111111-2222-4333-8444-555555555555"));
    assert_eq!(get(&q, "response_type"), Some("code"));
    assert_eq!(get(&q, "redirect_uri"), Some("http://127.0.0.1:1455/auth/callback"));
    assert_eq!(get(&q, "scope"), Some("openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"));
    assert_eq!(get(&q, "resource"), Some("https://api.openai.com/v1"));
    assert_eq!(get(&q, "code_challenge_method"), Some("S256"));
    assert_eq!(get(&q, "code_challenge"), Some(oauth::pkce_challenge(&a.pkce.verifier).as_str()));
    assert_eq!(get(&q, "state"), Some(a.state.as_str()));
    assert_eq!(get(&q, "nonce"), Some(a.nonce.as_str()));
    assert_ne!(a.state, a.nonce);
    // hints only on re-authorization
    assert_eq!(get(&q, "id_token_hint"), None);
    assert_eq!(get(&q, "login_hint"), None);
    assert_eq!(get(&q, "prompt"), None);
    // every value URL-encoded
    assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"));
    assert!(url.contains("scope=openid%20profile"));
}

#[test]
fn authorize_url_reauthorization() {
    let a = Attempt::new(54321, Some("oaiapp_abc".into()), "urn:uuid:h".into()).unwrap();
    let url = oauth::authorize_url(&a, &Hints { id_token_hint: Some("old.id.token"), login_hint: Some("u@example.com"), reconsent: true });
    let q = parse_query(url.split_once('?').unwrap().1);
    assert_eq!(get(&q, "client_id"), Some("oaiapp_abc"));
    assert_eq!(get(&q, "agent_name_hint"), None);
    assert_eq!(get(&q, "ext_agent_host_id"), Some("urn:uuid:h"));
    assert_eq!(get(&q, "id_token_hint"), Some("old.id.token"));
    assert_eq!(get(&q, "login_hint"), Some("u@example.com"));
    assert_eq!(get(&q, "prompt"), Some("consent"));
    assert_eq!(get(&q, "redirect_uri"), Some("http://127.0.0.1:54321/auth/callback"));
}

#[test]
fn callback_validation() {
    let newreg = Attempt::new(1, None, "h".into()).unwrap();
    let st = newreg.state.clone();
    let chk = |q: String, a: &Attempt| oauth::check_callback(&q, a);
    let code_of = |c: CallbackCheck| match c {
        CallbackCheck::Done(Err(e)) => e.code,
        other => panic!("{:?}", other),
    };
    assert_eq!(chk("code=c&state=wrong&client_id=oaiapp_x".into(), &newreg), CallbackCheck::Ignore);
    assert_eq!(chk(format!("code=c&state={st}&state={st}&client_id=oaiapp_x"), &newreg), CallbackCheck::Ignore);
    assert_eq!(chk("code=c".into(), &newreg), CallbackCheck::Ignore);
    assert_eq!(code_of(chk(format!("error=access_denied&state={st}"), &newreg)), "access_denied");
    assert_eq!(code_of(chk(format!("code=c&state={st}"), &newreg)), "registration_incomplete");
    assert_eq!(code_of(chk(format!("code=c&state={st}&client_id=dynamic_agent_client"), &newreg)), "registration_incomplete");
    assert_eq!(code_of(chk(format!("code=c&state={st}&client_id=bad%2Fid"), &newreg)), "registration_incomplete");
    assert_eq!(code_of(chk(format!("code=a&code=b&state={st}&client_id=oaiapp_x"), &newreg)), "registration_incomplete");
    let ok = chk(
        format!("code=AC&scope=chatgpt.tokens.use.direct+email+offline_access+openid+profile+resource.invoke&state={st}&client_id=oaiapp_new"),
        &newreg,
    );
    match ok {
        CallbackCheck::Done(Ok(c)) => {
            assert_eq!((c.code.as_str(), c.client_id.as_str()), ("AC", "oaiapp_new"));
            assert!(c.scope.unwrap().contains("chatgpt.tokens.use.direct email"));
        }
        o => panic!("{:?}", o),
    }
    let re = Attempt::new(1, Some("oaiapp_saved".into()), "h".into()).unwrap();
    let rs = re.state.clone();
    match chk(format!("code=AC&state={rs}"), &re) {
        CallbackCheck::Done(Ok(c)) => assert_eq!(c.client_id, "oaiapp_saved"),
        o => panic!("{:?}", o),
    }
    assert_eq!(code_of(chk(format!("code=AC&state={rs}&client_id=oaiapp_other"), &re)), "account_mismatch");
}

// ---------------------------------------------------------------- token responses

#[test]
fn token_response_parsing() {
    let ok = Json::parse(
        r#"{"access_token":"AT","refresh_token":"RT","id_token":"a.b.c","token_type":"Bearer","expires_in":3600,
            "scope":"chatgpt.tokens.use.direct email offline_access openid profile resource.invoke","earliest_refresh_at":1790034000}"#,
    )
    .unwrap();
    let t = oauth::parse_tokens(&ok, None).unwrap();
    assert_eq!((t.access_token.as_str(), t.refresh_token.as_deref(), t.expires_in), ("AT", Some("RT"), 3600));
    assert_eq!(t.scopes.len(), 6);
    assert_eq!(t.earliest_refresh_at, Some(Json::Num(1790034000.0)));

    let e = |s: &str, prev: Option<&[String]>| oauth::parse_tokens(&Json::parse(s).unwrap(), prev).unwrap_err().code;
    assert_eq!(e(r#"{"access_token":"AT","token_type":"Bearer","expires_in":3600,"scope":"openid offline_access"}"#, None), "invalid_token_response");
    assert_eq!(e(r#"{"access_token":"AT","refresh_token":"R","token_type":"mac","expires_in":3600,"scope":"openid"}"#, None), "invalid_token_response");
    assert_eq!(e(r#"{"access_token":"AT","refresh_token":"R","token_type":"Bearer","expires_in":0,"scope":"openid"}"#, None), "invalid_token_response");
    assert_eq!(e(r#"{"token_type":"Bearer","expires_in":1,"scope":"openid"}"#, None), "invalid_token_response");
    // refresh may omit scope → keep previous grant
    let prev = vec!["openid".to_string(), "chatgpt.tokens.use.direct".to_string()];
    let r = oauth::parse_tokens(&Json::parse(r#"{"access_token":"A2","refresh_token":"R2","token_type":"bearer","expires_in":3600}"#).unwrap(), Some(&prev)).unwrap();
    assert_eq!(r.scopes, prev);

    let err = oauth::oauth_error(400, &Json::parse(r#"{"error":"invalid_grant","error_description":"code expired"}"#).unwrap(), "", "x");
    assert_eq!((err.code.as_str(), err.message.as_str(), err.status), ("invalid_grant", "code expired", Some(400)));
    assert!(err.is_terminal_refresh());
}

// ---------------------------------------------------------------- ID token

#[test]
fn id_token_openssl_interop_and_claims() {
    let k = key();
    let keys = jwt::parse_jwks(&Json::parse(&jwks_json(&k)).unwrap()).unwrap();
    let ex = |aud: &'static str, nonce: Option<&'static str>, now: u64| jwt::Expect { client_id: aud, nonce, now };
    // Signed by OpenSSL: iat 1790032532, exp 1790036132, aud oaiapp_fixture, nonce fixed-nonce.
    let c = jwt::verify_id_token(&k.openssl_jwt, &keys, &ex("oaiapp_fixture", Some("fixed-nonce"), 1790033000)).unwrap();
    assert_eq!(c.str("sub"), Some("user-fixture"));
    let code = |t: &str, e: jwt::Expect| jwt::verify_id_token(t, &keys, &e).unwrap_err().code;
    assert_eq!(code(&k.openssl_jwt, ex("oaiapp_other", Some("fixed-nonce"), 1790033000)), "invalid_id_token");
    assert_eq!(code(&k.openssl_jwt, ex("oaiapp_fixture", Some("other"), 1790033000)), "invalid_id_token");
    assert_eq!(code(&k.openssl_jwt, ex("oaiapp_fixture", Some("fixed-nonce"), 1790036132 + 31)), "invalid_id_token");
    // tamper with payload / signature
    let parts: Vec<&str> = k.openssl_jwt.split('.').collect();
    let evil = b64url(br#"{"iss":"https://auth.openai.com","aud":"oaiapp_fixture","sub":"attacker","iat":1790032532,"exp":1790036132,"nonce":"fixed-nonce"}"#);
    assert_eq!(code(&format!("{}.{}.{}", parts[0], evil, parts[2]), ex("oaiapp_fixture", Some("fixed-nonce"), 1790033000)), "invalid_id_token");
    let mut sig = b64url_decode(parts[2]).unwrap();
    sig[100] ^= 1;
    assert_eq!(code(&format!("{}.{}.{}", parts[0], parts[1], b64url(&sig)), ex("oaiapp_fixture", Some("fixed-nonce"), 1790033000)), "invalid_id_token");
    // alg:none is rejected
    let none = format!("{}.{}.", b64url(br#"{"alg":"none"}"#), parts[1]);
    assert_eq!(code(&none, ex("oaiapp_fixture", Some("fixed-nonce"), 1790033000)), "invalid_id_token");
    // our signer agrees with the verifier; wrong issuer rejected even when signed
    let now = 1_800_000_000;
    let good = sign(&k, &claims("oaiapp_a", "s", None, now));
    assert!(jwt::verify_id_token(&good, &keys, &ex("oaiapp_a", None, now)).is_ok());
    let mut bad_iss = claims("oaiapp_a", "s", None, now);
    bad_iss.set("iss", "https://evil.example");
    assert_eq!(code(&sign(&k, &bad_iss), ex("oaiapp_a", None, now)), "invalid_id_token");
    // multi-valued aud requires azp == client id
    let mut multi = claims("oaiapp_a", "s", None, now);
    multi.set("aud", Json::Arr(vec!["oaiapp_a".into(), "other".into()]));
    assert_eq!(code(&sign(&k, &multi), ex("oaiapp_a", None, now)), "invalid_id_token");
    multi.set("azp", "oaiapp_a");
    assert!(jwt::verify_id_token(&sign(&k, &multi), &keys, &ex("oaiapp_a", None, now)).is_ok());
}

// ---------------------------------------------------------------- SSE / Responses

#[test]
fn sse_parser_framing() {
    let mut p = SseParser::default();
    let mut out = Vec::new();
    let raw = b": keepalive\r\nevent: response.output_text.delta\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata:x\n\ndata\n\nevent: lonely\n\nid: 5\ndata: tail\r";
    // feed byte by byte to exercise CRLF split across chunks
    for b in raw.iter() {
        p.feed(&[*b], &mut out);
    }
    p.finish(&mut out);
    assert_eq!(
        out,
        vec![
            SseEvent { event: Some("response.output_text.delta".into()), data: "{\"a\":\n1}".into() },
            SseEvent { event: None, data: "x".into() },
            SseEvent { event: None, data: "".into() },
        ]
    );
    // the trailing "data: tail" event had no blank line → discarded at EOF
}

fn sse(events: &[&str]) -> String {
    events.iter().map(|e| {
        let ty = Json::parse(e).unwrap().str("type").unwrap().to_string();
        format!("event: {}\ndata: {}\n\n", ty, e)
    }).collect()
}

#[test]
fn stream_terminal_events() {
    let run = |body: String| {
        let mut deltas = String::new();
        let r = responses::consume_stream(&mut std::io::Cursor::new(body.into_bytes()), None, &mut |ev| {
            if ev.str("type") == Some("response.output_text.delta") {
                deltas.push_str(ev.str("delta").unwrap_or(""));
            }
        });
        (r, deltas)
    };
    let (r, d) = run(sse(&[
        r#"{"type":"response.created","response":{"id":"r1"}}"#,
        r#"{"type":"response.output_text.delta","delta":"Hello, "}"#,
        r#"{"type":"response.output_text.delta","delta":"world!"}"#,
        r#"{"type":"response.completed","response":{"id":"r1","status":"completed"}}"#,
    ]));
    assert_eq!(d, "Hello, world!");
    assert_eq!(r.unwrap().str("status"), Some("completed"));

    let (r, d) = run(sse(&[
        r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}}"#,
    ]));
    assert_eq!(d, "Hi");
    assert_eq!(r.unwrap_err().code, "subscription_sharing_usage_limit_exceeded");

    let (r, _) = run(sse(&[r#"{"type":"response.output_text.delta","delta":"cut"}"#]));
    assert_eq!(r.unwrap_err().code, "stream_interrupted");
    let (r, _) = run(sse(&[r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#]));
    assert_eq!(r.unwrap_err().code, "response_incomplete");
    let (r, _) = run(sse(&[r#"{"type":"error","code":"server_error","message":"boom"}"#]));
    assert_eq!(r.unwrap_err().code, "server_error");
    let (r, _) = run("data: {not json}\n\n".into());
    assert_eq!(r.unwrap_err().code, "invalid_stream");
}

#[test]
fn api_errors_and_body() {
    let e = responses::api_error(503, &Json::parse(r#"{"detail":"direct routing unavailable"}"#).unwrap(), "");
    assert_eq!((e.code.as_str(), e.message.as_str()), ("http_503", "direct routing unavailable"));
    assert!(e.is_retryable());
    let e = responses::api_error(
        400,
        &Json::parse(r#"{"error":{"code":"subscription_sharing_unsupported_capability","message":"no","param":"tools[0]"}}"#).unwrap(),
        "",
    );
    assert_eq!((e.code.as_str(), e.param.as_deref()), ("subscription_sharing_unsupported_capability", Some("tools[0]")));

    let b = responses::request_body(
        "gpt-x",
        Json::Arr(vec![Json::obj().with("role", "user").with("content", "hi")]),
        Some("be brief"),
        vec![("temperature".into(), Json::Num(0.2)), ("store".into(), Json::Bool(true)), ("reasoning".into(), Json::obj().with("effort", "low"))],
    );
    assert_eq!(
        b.to_string(),
        r#"{"model":"gpt-x","input":[{"role":"user","content":"hi"}],"instructions":"be brief","reasoning":{"effort":"low"},"store":false,"stream":true}"#
    );

    let m = responses::parse_models(
        &Json::parse(r#"{"models":[{"slug":"b","display_name":"B","visibility":"list"},{"slug":"h","display_name":"H","visibility":"hide"},{"slug":"a","display_name":"A","visibility":"list"},{"slug":"","display_name":"Z","visibility":"list"}]}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(m.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(), vec!["b", "a"]);
}

// ---------------------------------------------------------------- full flows

/// Simulated browser: hit the loopback callback (a stray request first, then the real one).
fn browser(url: &str, issued: &'static str, include_client_id: bool) {
    let q = parse_query(url.split_once('?').unwrap().1);
    let redirect = get(&q, "redirect_uri").unwrap().to_string();
    let state = get(&q, "state").unwrap().to_string();
    let port: u16 = redirect.split(':').nth(2).unwrap().split('/').next().unwrap().parse().unwrap();
    let hit = move |path: String| -> String {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", path, port).unwrap();
        let mut r = String::new();
        s.read_to_string(&mut r).unwrap();
        r
    };
    std::thread::spawn(move || {
        assert!(hit("/favicon.ico".into()).starts_with("HTTP/1.1 404"));
        assert!(hit("/auth/callback?code=x&state=forged".into()).starts_with("HTTP/1.1 400"));
        let cid = if include_client_id { format!("&client_id={}", issued) } else { String::new() };
        let r = hit(format!("/auth/callback?code=AUTHCODE&scope=chatgpt.tokens.use.direct+openid&state={}{}", state, cid));
        assert!(r.starts_with("HTTP/1.1 200") && r.contains("cache-control: no-store"), "{}", r);
    });
}

struct World {
    mock: Mock,
    siwc: Siwc,
    nonce: Arc<Mutex<String>>,
}

const NOW: u64 = 1_800_000_000;

fn world(tag: &str, sub: &'static str, issued: &'static str) -> World {
    world_at(tmpdir(tag), sub, issued)
}

fn world_at(dir: std::path::PathBuf, sub: &'static str, issued: &'static str) -> World {
    let k = key();
    let jwks = jwks_json(&k);
    let nonce: Arc<Mutex<String>> = Arc::default();
    let n2 = nonce.clone();
    let mock = Mock::new(move |r: &Request| {
        let body = String::from_utf8_lossy(&r.body).to_string();
        Ok(match r.url.as_str() {
            oauth::DISCOVERY_URL => (200, "application/json", discovery()),
            "https://auth.openai.com/.well-known/jwks.json" => (200, "application/json", jwks.clone()),
            oauth::TOKEN_URL => {
                let f = form_of(&body);
                if get(&f, "grant_type") == Some("refresh_token") {
                    match get(&f, "refresh_token") {
                        Some("RT-dead") => (400, "application/json", r#"{"error":"invalid_grant","error_description":"revoked"}"#.into()),
                        Some("RT-net") => return Err("connection reset".into()),
                        _ => (200, "application/json", r#"{"access_token":"AT2","refresh_token":"RT2","token_type":"Bearer","expires_in":3600,"earliest_refresh_at":1800003000}"#.into()),
                    }
                } else {
                    let idt = sign(&key(), &claims(issued, sub, Some(&n2.lock().unwrap()), NOW));
                    (200, "application/json", Json::obj()
                        .with("access_token", "AT1").with("refresh_token", "RT1").with("id_token", idt)
                        .with("token_type", "Bearer").with("expires_in", 3600u64)
                        .with("scope", "chatgpt.tokens.use.direct email offline_access openid profile resource.invoke")
                        .to_string())
                }
            }
            "https://auth.openai.com/api/accounts/oauth/revoke" => (200, "text/plain", String::new()),
            responses::MODELS_URL => (200, "application/json", r#"{"models":[{"slug":"gpt-a","display_name":"GPT A","visibility":"list"}]}"#.into()),
            responses::RESPONSES_URL => (200, "text/event-stream; charset=utf-8", sse(&[
                r#"{"type":"response.output_text.delta","delta":"Hello, world!"}"#,
                r#"{"type":"response.completed","response":{"status":"completed"}}"#,
            ])),
            u => (404, "text/plain", format!("unexpected {}", u)),
        })
    });
    let mut siwc = Siwc::new(Box::new(mock.clone()), Store::new(dir));
    siwc.clock = || NOW;
    World { mock, siwc, nonce }
}

fn login(w: &World, new_account: bool, issued: &'static str, include_client_id: bool) -> crate::Result<Profile> {
    let nonce = w.nonce.clone();
    let mut seen_url = String::new();
    let r = w.siwc.login(LoginOpts {
        new_account,
        client_id: None,
        reconsent: false,
        timeout: Duration::from_secs(20),
        open: &mut |url: &str| {
            seen_url = url.to_string();
            let q = parse_query(url.split_once('?').unwrap().1);
            *nonce.lock().unwrap() = get(&q, "nonce").unwrap().to_string();
            browser(url, issued, include_client_id);
            true
        },
        notice: &mut |_m: &str| {},
    });
    let q = parse_query(seen_url.split_once('?').unwrap().1);
    if new_account {
        assert_eq!(get(&q, "client_id"), Some("dynamic_agent_client"));
        assert_eq!(get(&q, "agent_name_hint"), Some("minimal-harness"));
    } else {
        assert_eq!(get(&q, "client_id"), Some(issued));
        assert_eq!(get(&q, "agent_name_hint"), None);
        assert!(get(&q, "id_token_hint").is_some());
        assert_eq!(get(&q, "login_hint"), Some("me@example.com"));
    }
    r
}

#[test]
fn full_login_then_reauth_and_inference() {
    let w = world("login", "user-1", "oaiapp_new");
    let p = login(&w, true, "oaiapp_new", true).unwrap();
    assert_eq!((p.client_id.as_str(), p.status.as_str(), p.subject.as_deref()), ("oaiapp_new", "connected", Some("user-1")));
    assert!(p.sharing());
    assert_eq!(w.siwc.store.active().as_deref(), Some("oaiapp_new"));
    let saved = w.siwc.store.load("oaiapp_new").unwrap().unwrap();
    assert_eq!(saved, p);
    assert_eq!(saved.ext_agent_host_id, w.siwc.store.host_id().unwrap());

    // code exchange request carried the issued id, verifier, same redirect and resource
    let calls = w.mock.calls();
    let tok = calls.iter().find(|c| c.1 == oauth::TOKEN_URL).unwrap();
    let f = form_of(&tok.2);
    assert_eq!(get(&f, "grant_type"), Some("authorization_code"));
    assert_eq!(get(&f, "client_id"), Some("oaiapp_new"));
    assert_eq!(get(&f, "code"), Some("AUTHCODE"));
    assert_eq!(get(&f, "resource"), Some("https://api.openai.com/v1"));
    assert!(get(&f, "redirect_uri").unwrap().starts_with("http://127.0.0.1:"));
    assert_eq!(get(&f, "code_verifier").unwrap().len(), 43);
    assert!(get(&f, "client_secret").is_none());

    // re-authorization of the same account (callback omits client_id)
    let p2 = login(&w, false, "oaiapp_new", false).unwrap();
    assert_eq!(p2.client_id, "oaiapp_new");

    // models + inference use the bearer token and the mandatory body flags
    let models = w.siwc.models(None).unwrap();
    assert_eq!(models[0].slug, "gpt-a");
    let body = responses::request_body("gpt-a", Json::Arr(vec![Json::obj().with("role", "user").with("content", "Say exactly: Hello, world!")]), None, vec![]);
    let mut text = String::new();
    w.siwc
        .stream(None, &body, None, &mut |ev| {
            if let Some(d) = ev.str("delta") {
                text.push_str(d)
            }
        })
        .unwrap();
    assert_eq!(text, "Hello, world!");
    let last = w.mock.calls().pop().unwrap();
    assert_eq!(last.1, responses::RESPONSES_URL);
    assert!(last.2.ends_with(r#""store":false,"stream":true}"#));
    std::fs::remove_dir_all(&w.siwc.store.dir).unwrap();
}

#[test]
fn reauth_as_different_account_is_rejected() {
    let w = world("mismatch", "user-1", "oaiapp_m");
    login(&w, true, "oaiapp_m", true).unwrap();
    let before = w.siwc.store.load("oaiapp_m").unwrap().unwrap();
    let w2 = world_at(w.siwc.store.dir.clone(), "user-2", "oaiapp_m");
    let e = login(&w2, false, "oaiapp_m", true).unwrap_err();
    assert_eq!(e.code, "account_mismatch");
    assert_eq!(w.siwc.store.load("oaiapp_m").unwrap().unwrap(), before, "credentials not replaced");
    std::fs::remove_dir_all(&w.siwc.store.dir).unwrap();
}

fn seed(w: &World, rt: &str, saved_at: u64) -> Profile {
    let k = key();
    let p = Profile {
        client_id: "oaiapp_r".into(),
        ext_agent_host_id: "urn:uuid:h".into(),
        status: "connected".into(),
        email: Some("me@example.com".into()),
        issuer: jwt::ISSUER.into(),
        subject: Some("user-1".into()),
        id_token: Some(sign(&k, &claims("oaiapp_r", "user-1", None, saved_at))),
        access_token: Some("AT1".into()),
        refresh_token: Some(rt.into()),
        token_type: Some("bearer".into()),
        expires_in: 3600,
        scopes: vec!["openid".into(), "offline_access".into(), "chatgpt.tokens.use.direct".into()],
        saved_at,
        earliest_refresh_at: None,
        name: None,
    };
    w.siwc.store.save(&p).unwrap();
    w.siwc.store.set_active("oaiapp_r").unwrap();
    p
}

#[test]
fn refresh_policy() {
    let w = world("refresh", "user-1", "oaiapp_r");
    // fresh token: no network
    seed(&w, "RT1", NOW - 100);
    assert_eq!(w.siwc.ensure_fresh(None).unwrap().access_token.as_deref(), Some("AT1"));
    assert!(w.mock.calls().is_empty());
    // near expiry → refresh with the documented form, rotate everything together
    seed(&w, "RT1", NOW - 3500);
    let p = w.siwc.ensure_fresh(None).unwrap();
    assert_eq!((p.access_token.as_deref(), p.refresh_token.as_deref(), p.saved_at), (Some("AT2"), Some("RT2"), NOW));
    assert_eq!(p.scopes.len(), 3, "scope omitted on refresh keeps the grant");
    assert_eq!(w.siwc.store.load("oaiapp_r").unwrap().unwrap(), p);
    let f = form_of(&w.mock.calls()[0].2);
    assert_eq!(
        f,
        vec![
            ("grant_type".into(), "refresh_token".into()),
            ("client_id".into(), "oaiapp_r".into()),
            ("refresh_token".into(), "RT1".into()),
            ("resource".into(), "https://api.openai.com/v1".into()),
        ]
    );
    assert!(!w.siwc.store.dir.join("accounts/oaiapp_r.lock").exists(), "lock released");
    // transient failure keeps credentials
    seed(&w, "RT-net", NOW - 3500);
    assert_eq!(w.siwc.ensure_fresh(None).unwrap_err().code, "network_error");
    assert_eq!(w.siwc.store.load("oaiapp_r").unwrap().unwrap().refresh_token.as_deref(), Some("RT-net"));
    // terminal failure clears tokens but keeps the registration
    seed(&w, "RT-dead", NOW - 3500);
    assert_eq!(w.siwc.ensure_fresh(None).unwrap_err().code, "invalid_grant");
    let p = w.siwc.store.load("oaiapp_r").unwrap().unwrap();
    assert_eq!((p.status.as_str(), p.access_token.is_none(), p.refresh_token.is_none()), ("expired", true, true));
    assert_eq!((p.client_id.as_str(), p.subject.as_deref()), ("oaiapp_r", Some("user-1")));
    assert_eq!(w.siwc.ensure_fresh(None).unwrap_err().code, "not_signed_in");
    std::fs::remove_dir_all(&w.siwc.store.dir).unwrap();
}

#[test]
fn logout_revokes_and_keeps_registration() {
    let w = world("logout", "user-1", "oaiapp_r");
    seed(&w, "RT1", NOW);
    assert!(w.siwc.logout(None).unwrap());
    let rev = w.mock.calls().into_iter().find(|c| c.1.ends_with("/oauth/revoke")).unwrap();
    assert_eq!(rev.2, "token=RT1&token_type_hint=refresh_token&client_id=oaiapp_r");
    let p = w.siwc.store.load("oaiapp_r").unwrap().unwrap();
    assert_eq!((p.status.as_str(), p.refresh_token.is_none(), p.client_id.as_str()), ("signed_out", true, "oaiapp_r"));
    assert!(p.id_token.is_some(), "id_token kept for id_token_hint");
    std::fs::remove_dir_all(&w.siwc.store.dir).unwrap();
}

#[test]
fn plan_scope_required_for_inference() {
    let w = world("scope", "user-1", "oaiapp_r");
    let mut p = seed(&w, "RT1", NOW);
    p.scopes = vec!["openid".into(), "offline_access".into()];
    w.siwc.store.save(&p).unwrap();
    assert_eq!(w.siwc.models(None).unwrap_err().code, "plan_usage_not_enabled");
    assert!(w.mock.calls().is_empty());
    std::fs::remove_dir_all(&w.siwc.store.dir).unwrap();
}
