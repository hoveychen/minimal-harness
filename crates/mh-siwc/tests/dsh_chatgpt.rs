//! End to end with a mock Codex Responses server: the dsh-like harness on the ChatGPT/Codex
//! provider reads a file, edits it and finishes. Tool calls round-trip through the `harness`
//! namespace.

use mh_core::json::Json;
use mh_harness_dsh::{Agent, Config};
use mh_siwc::provider::{ChatGpt, NAMESPACE};
use mh_siwc::transport::{Request, Response, Transport};
use mh_siwc::{Account, AccountStatus, AuthProvider, Siwc, Store};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

struct Mock {
    file: String,
    bodies: Arc<Mutex<Vec<Json>>>,
}

fn sse(evs: &[Json]) -> String {
    evs.iter().map(|e| format!("event: {}\ndata: {}\n\n", e.str("type").unwrap(), e.to_string())).collect()
}

fn ev(ty: &str) -> Json {
    Json::obj().with("type", ty)
}

fn call_events(call_id: &str, name: &str, args: &str) -> Vec<Json> {
    let item = Json::obj()
        .with("type", "function_call")
        .with("id", format!("fc_{}", call_id))
        .with("call_id", call_id)
        .with("namespace", NAMESPACE)
        .with("name", name)
        .with("arguments", args);
    let mut added = item.clone();
    added.set("arguments", "");
    let reasoning = Json::obj()
        .with("type", "reasoning")
        .with("id", format!("rs_{}", call_id))
        .with("summary", Json::Arr(vec![Json::obj().with("type", "summary_text").with("text", "thinking")]))
        .with("encrypted_content", format!("ENC_{}", call_id));
    vec![
        ev("response.created"),
        ev("response.reasoning_summary_text.delta").with("delta", "thinking"),
        ev("response.output_item.done").with("item", reasoning.clone()),
        ev("response.output_item.added").with("item", added),
        ev("response.function_call_arguments.delta").with("delta", &args[..args.len() / 2]),
        ev("response.function_call_arguments.delta").with("delta", &args[args.len() / 2..]),
        ev("response.output_item.done").with("item", item.clone()),
        ev("response.completed").with("response", Json::obj().with("output", Json::Arr(vec![reasoning, item])).with("usage", usage())),
    ]
}

fn usage() -> Json {
    Json::obj()
        .with("input_tokens", 100u64)
        .with("input_tokens_details", Json::obj().with("cached_tokens", 40u64))
        .with("output_tokens", 7u64)
}

impl Transport for Mock {
    fn send(&self, req: Request) -> Result<Response, String> {
        assert_eq!(req.url, mh_siwc::responses::RESPONSES_URL);
        assert!(req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer AT"));
        assert!(req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("chatgpt-account-id") && v == "acc_dsh_1"));
        let body = Json::parse(std::str::from_utf8(&req.body).unwrap()).unwrap();
        let input = body.get("input").unwrap().as_arr().unwrap();
        let outputs = input.iter().filter(|i| i.str("type") == Some("function_call_output")).count();
        let has_tools = body.get("tools").is_some();
        self.bodies.lock().unwrap().push(body.clone());
        let evs = if !has_tools {
            let msg = Json::obj()
                .with("type", "message")
                .with("role", "assistant")
                .with("content", Json::Arr(vec![Json::obj().with("type", "output_text").with("text", "aux")]));
            vec![ev("response.completed").with("response", Json::obj().with("output", Json::Arr(vec![msg])).with("usage", usage()))]
        } else {
            match outputs {
                0 => call_events("c1", "read", &Json::obj().with("file_path", self.file.as_str()).to_string()),
                1 => call_events(
                    "c2",
                    "edit",
                    &Json::obj()
                        .with("file_path", self.file.as_str())
                        .with("old_string", "hello")
                        .with("new_string", "goodbye")
                        .to_string(),
                ),
                _ => {
                    let msg = Json::obj()
                        .with("type", "message")
                        .with("id", "msg_1")
                        .with("role", "assistant")
                        .with("content", Json::Arr(vec![Json::obj().with("type", "output_text").with("text", "Done.")]));
                    vec![
                        ev("response.output_text.delta").with("delta", "Do"),
                        ev("response.output_text.delta").with("delta", "ne."),
                        ev("response.output_item.done").with("item", msg.clone()),
                        // no `output` in the completed response: the streamed items are used
                        ev("response.completed").with("response", Json::obj().with("usage", usage())),
                    ]
                }
            }
        };
        Ok(Response::from_bytes(
            200,
            vec![("content-type".into(), "text/event-stream; charset=utf-8".into())],
            sse(&evs).into_bytes(),
        ))
    }
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("mh-siwc-e2e-{}-{}-{}", tag, std::process::id(), mh_core::util::rand64()));
    std::fs::create_dir_all(&d).unwrap();
    mh_harness_dsh::config::canonical_dir(&d).unwrap()
}

#[test]
fn dsh_reads_edits_and_finishes_on_chatgpt() {
    let home = tmpdir("home");
    let work = tmpdir("work");
    let file = work.join("greet.txt");
    std::fs::write(&file, "hello world\n").unwrap();

    let store = Store::new(home.join("codex"));
    let now = mh_siwc::unix_now();
    store
        .save(&Account {
            id: "u_dsh".into(),
            provider: AuthProvider::Codex,
            email: Some("dsh@example.com".into()),
            name: None,
            account_id: Some("acc_dsh_1".into()),
            plan: Some("Codex Plus".into()),
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            id_token: None,
            expires_at: now + 3600,
            scopes: vec!["openid".into(), "offline_access".into()],
            status: AccountStatus::Active,
            saved_at: now,
        })
        .unwrap();
    store.set_active("u_dsh").unwrap();

    let bodies = Arc::new(Mutex::new(Vec::new()));
    let siwc = Siwc::new(Box::new(Mock { file: file.display().to_string(), bodies: bodies.clone() }), store);
    let llm = Arc::new(ChatGpt { siwc, model: "gpt-test".into(), account: None, dump: None });

    let mut cfg = Config::default();
    cfg.workdir = work.clone();
    cfg.effort = "high".into();
    let mut a = Agent::new(cfg, llm, "sess-1");
    let abort = AtomicBool::new(false);
    let mut events = Vec::new();
    a.turn("Change hello to goodbye in greet.txt", &abort, &mut |e| events.push(e)).unwrap();

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "goodbye world\n");

    let bodies = bodies.lock().unwrap();
    let steps: Vec<&Json> = bodies.iter().filter(|b| b.get("tools").is_some()).collect();
    assert_eq!(steps.len(), 3, "read, edit, final");

    // request shape: namespace tools, instructions, no unsupported fields, stateless flags
    let b0 = steps[0];
    let tools = b0.get("tools").unwrap().as_arr().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].str("type"), Some("namespace"));
    assert_eq!(tools[0].str("name"), Some(NAMESPACE));
    let fns = tools[0].get("tools").unwrap().as_arr().unwrap();
    assert_eq!(fns.len(), mh_harness_dsh::tools::defs().len());
    assert!(fns.iter().all(|f| f.str("type") == Some("function") && f.get("strict").and_then(|s| s.as_bool()) == Some(false)));
    assert!(fns.iter().any(|f| f.str("name") == Some("read")) && fns.iter().any(|f| f.str("name") == Some("edit")));
    assert!(b0.str("instructions").unwrap().len() > 100);
    for k in ["max_output_tokens", "temperature", "previous_response_id", "metadata", "user"] {
        assert!(b0.get(k).is_none(), "{} must not be sent", k);
    }
    assert_eq!(b0.get("store").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(b0.get("stream").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(b0.get("reasoning").unwrap().str("effort"), Some("high"));
    assert_eq!(b0.get("include").unwrap().to_string(), r#"["reasoning.encrypted_content"]"#);
    let roles = |b: &Json| b.get("input").unwrap().as_arr().unwrap().iter().filter_map(|i| i.str("role").map(String::from)).collect::<Vec<_>>();
    assert!(steps.iter().all(|b| !roles(b).iter().any(|r| r == "system")), "no system items");

    // the final request replays both calls with their namespace, the outputs and the reasoning
    let input = steps[2].get("input").unwrap().as_arr().unwrap();
    let calls: Vec<&Json> = input.iter().filter(|i| i.str("type") == Some("function_call")).collect();
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0].str("call_id"), calls[0].str("name"), calls[0].str("namespace")), (Some("c1"), Some("read"), Some(NAMESPACE)));
    assert_eq!((calls[1].str("call_id"), calls[1].str("name"), calls[1].str("namespace")), (Some("c2"), Some("edit"), Some(NAMESPACE)));
    let outs: Vec<&Json> = input.iter().filter(|i| i.str("type") == Some("function_call_output")).collect();
    assert_eq!(outs[0].str("call_id"), Some("c1"));
    assert!(outs[0].str("output").unwrap().contains("hello world"));
    assert_eq!(outs[1].str("call_id"), Some("c2"));
    let rs: Vec<&Json> = input.iter().filter(|i| i.str("type") == Some("reasoning")).collect();
    assert_eq!(rs.len(), 2);
    assert_eq!((rs[0].str("id"), rs[0].str("encrypted_content")), (Some("rs_c1"), Some("ENC_c1")));
    // order: reasoning precedes its call, outputs follow their calls
    let pos = |pred: &dyn Fn(&Json) -> bool| input.iter().position(|i| pred(i)).unwrap();
    assert!(pos(&|i| i.str("id") == Some("rs_c1")) < pos(&|i| i.str("call_id") == Some("c1") && i.str("type") == Some("function_call")));
    assert!(pos(&|i| i.str("call_id") == Some("c1") && i.str("type") == Some("function_call")) < pos(&|i| i.str("call_id") == Some("c1") && i.str("type") == Some("function_call_output")));

    // streamed events reached the harness: text, tool calls, usage
    let ts: Vec<&str> = events.iter().filter_map(|e| e.str("t")).collect();
    assert!(ts.contains(&"tool_call") && ts.contains(&"tool_result") && ts.contains(&"text") && ts.contains(&"usage"), "{:?}", ts);
    let text: String = events.iter().filter(|e| e.str("t") == Some("text")).filter_map(|e| e.str("d")).collect();
    assert_eq!(text, "Done.");
    assert!(a.totals.prompt >= 300 && a.totals.cache_hit >= 120);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&work);
}
