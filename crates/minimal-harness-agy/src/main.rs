//! `minimal-harness-agy`: the agy-like harness (Antigravity CLI 1.5.12's prompt, tools, message
//! wrapping and checkpoint compaction) on the public Gemini API, headless.
//!
//! `exec [flags] "prompt"` runs the prompt until the session settles (subagents and background
//! tasks included) and prints the event stream on stdout, one JSON object per line. Several
//! prompts run in one session with ` ;; ` (`/compact` compacts). Exit status: 0 when every turn
//! completed, 1 when one failed, 2 on bad usage. `stdio` / `mcp`: the long-lived modes
//! (`docs/stdio-protocol.md`). `models` lists the model ids the key can use.

mod serve;

use mh_core::json::Json;
use mh_core::provider::Provider;
use mh_core::session::{Session, Start, BUSY};
use mh_harness_agy::{wire, Cfg, EFFORTS, HARNESS};
use mh_provider_gemini::{Auth, Client, HttpTransport, SubscriptionOAuth};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const HELP: &str = "minimal-harness-agy exec [flags] \"prompt\"   (chain prompts with \" ;; \"; /compact compacts)
minimal-harness-agy stdio [flags]              JSON-RPC 2.0 sessions on stdin/stdout (docs/stdio-protocol.md)
minimal-harness-agy mcp [flags]                MCP server (stdio): tools run, reply
minimal-harness-agy models [flags]             list usable model ids
minimal-harness-agy login [--no-browser]       sign in to an AGY subscription account via OAuth
minimal-harness-agy accounts [use <ID|EMAIL>]  list saved AGY accounts or switch active
minimal-harness-agy refresh [--account ID]     refresh the AGY access token now
minimal-harness-agy logout [--account ID]      remove saved AGY credentials
minimal-harness-agy version

exec prints one JSON event per line on stdout (session.started, turn.started, item.*, usage, ..., turn.completed|turn.failed)
and returns once the session has settled (no subagent running, no background task pending).

Provider (AGY subscription OAuth or public Gemini API):
  --auth MODE           auto (default) | subscription | api-key            env MH_AUTH
  --account SEL         AGY subscription account id or email               env MH_AGY_ACCOUNT
  --base-url URL        override endpoint (default daily-cloudcode-pa.googleapis.com for subscription,
                        generativelanguage.googleapis.com for api-key)     env GOOGLE_GEMINI_BASE_URL / MH_BASE_URL
  --api-key KEY         AI Studio API key                                  env GEMINI_API_KEY / MH_API_KEY
  --model M             default gemini-4-neon                              env MH_MODEL
  --model-flash-lite M, --model-flash M, --model-pro M
                        models behind invoke_subagent's Model aliases (unset: inherit)
  --llm-proxy URL       forward proxy for model traffic                    env MH_LLM_PROXY
  --user-agent UA       override HTTP User-Agent header                    env MH_USER_AGENT
  --dump-requests FILE  append every request body (JSONL)                  env MH_DUMP_REQUESTS
Harness:
  --workdir DIR         default the current directory                      env MH_WORKDIR
  --effort E            off|minimal|low|medium|high|xhigh|max (default medium)  env MH_EFFORT
  --compact-at N        checkpoint once a prompt passes N tokens (default 840000, 0 = never)
  --app-data-dir DIR    default ~/.minimal-harness/agy (MCP schemas, artifacts)  env MH_AGY_APP_DATA_DIR
  --skills-dir DIR      default ~/.gemini/skills (<skill>/SKILL.md)         env MH_SKILLS_DIR
  --mcp-config FILE|URL mcpServers JSON (default off)                       env MH_MCP_CONFIG
  --function-response-role R
                        user (default: the public API's convention) | model (agy's form)";

pub struct Opts {
    auth: String,
    account: Option<String>,
    base_url: Option<String>,
    api_key: String,
    model: String,
    aliases: Vec<(String, String)>,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
    workdir: PathBuf,
    effort: String,
    compact_at: u64,
    app_data_dir: PathBuf,
    skills_dir: PathBuf,
    mcp_config: String,
    fr_model: bool,
    #[cfg(feature = "cua")]
    cua_driver: String,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into()))
}

fn parse(args: &[String]) -> Result<(Opts, String), String> {
    let mut o = Opts {
        auth: "auto".into(),
        account: None,
        base_url: None,
        api_key: String::new(),
        model: "gemini-4-neon".into(),
        aliases: Vec::new(),
        llm_proxy: None,
        user_agent: None,
        dump: None,
        workdir: PathBuf::from("."),
        effort: "medium".into(),
        compact_at: mh_harness_agy::DEFAULT_COMPACT_AT,
        app_data_dir: home().join(".minimal-harness").join("agy"),
        skills_dir: home().join(".gemini").join("skills"),
        mcp_config: "off".into(),
        fr_model: false,
        #[cfg(feature = "cua")]
        cua_driver: mh_cua::DEFAULT.into(),
    };
    let mut kv: Vec<(String, String)> = Vec::new();
    for (env, key) in [
        ("MH_AUTH", "auth"),
        ("MH_AGY_ACCOUNT", "account"),
        ("GOOGLE_GEMINI_BASE_URL", "base_url"),
        ("GEMINI_API_KEY", "api_key"),
        ("MH_BASE_URL", "base_url"),
        ("MH_API_KEY", "api_key"),
        ("MH_MODEL", "model"),
        ("MH_LLM_PROXY", "llm_proxy"),
        ("MH_USER_AGENT", "user_agent"),
        ("MH_DUMP_REQUESTS", "dump_requests"),
        ("MH_WORKDIR", "workdir"),
        ("MH_EFFORT", "effort"),
        ("MH_AGY_APP_DATA_DIR", "app_data_dir"),
        ("MH_SKILLS_DIR", "skills_dir"),
        ("MH_MCP_CONFIG", "mcp_config"),
        #[cfg(feature = "cua")]
        ("MH_CUA_DRIVER", "cua_driver"),
    ] {
        if let Ok(v) = std::env::var(env) {
            kv.push((key.into(), v));
        }
    }
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.strip_prefix("--") {
            Some("") => {
                rest.extend(args[i + 1..].iter().cloned());
                break;
            }
            Some(k) => {
                if let Some((k, v)) = k.split_once('=') {
                    kv.push((k.replace('-', "_"), v.into()));
                } else if i + 1 < args.len() {
                    kv.push((k.replace('-', "_"), args[i + 1].clone()));
                    i += 1;
                } else {
                    return Err(format!("missing value for --{}", k));
                }
            }
            None => rest.push(a.clone()),
        }
        i += 1;
    }
    let opt = |v: String| if v.is_empty() || v == "none" { None } else { Some(v) };
    for (k, v) in kv {
        match k.as_str() {
            "auth" => o.auth = v,
            "account" => o.account = opt(v),
            "base_url" => o.base_url = opt(v),
            "api_key" => o.api_key = v,
            "model" => o.model = v,
            "model_flash_lite" | "model_flash" | "model_pro" => o.aliases.push((k["model_".len()..].to_string(), v)),
            "llm_proxy" => o.llm_proxy = opt(v),
            "user_agent" => o.user_agent = opt(v),
            "dump_requests" => o.dump = opt(v),
            "workdir" => o.workdir = PathBuf::from(v),
            "effort" => o.effort = v,
            "compact_at" => o.compact_at = v.parse().map_err(|_| format!("bad compact-at: {}", v))?,
            "app_data_dir" => o.app_data_dir = PathBuf::from(v),
            "skills_dir" => o.skills_dir = PathBuf::from(v),
            "mcp_config" => o.mcp_config = v,
            #[cfg(feature = "cua")]
            "cua_driver" => o.cua_driver = v,
            "function_response_role" => {
                o.fr_model = match v.as_str() {
                    "user" => false,
                    "model" => true,
                    _ => return Err(format!("function-response-role must be user or model, got {}", v)),
                }
            }
            _ => return Err(format!("unknown option --{}", k.replace('_', "-"))),
        }
    }
    if !matches!(o.auth.as_str(), "auto" | "subscription" | "api-key") {
        return Err(format!("auth must be auto|subscription|api-key, got {}", o.auth));
    }
    if !EFFORTS.contains(&o.effort.as_str()) {
        return Err(format!("effort must be one of {}, got {}", EFFORTS.join("|"), o.effort));
    }
    o.workdir = std::fs::canonicalize(&o.workdir).map_err(|e| format!("workdir {}: {}", o.workdir.display(), e))?;
    Ok((o, rest.join(" ")))
}

fn has_active_subscription(account: Option<&str>, store_override: Option<&mh_auth::Store>) -> bool {
    let owned;
    let store = match store_override {
        Some(s) => s,
        None => match mh_auth::Store::for_provider(mh_auth::Provider::Agy) {
            Ok(s) => {
                owned = s;
                &owned
            }
            Err(_) => return false,
        },
    };
    store.resolve(account).ok().is_some_and(|a| a.is_active())
}

fn client_with_store(o: &Opts, model: &str, store_override: Option<mh_auth::Store>) -> Result<Client, String> {
    let use_subscription = match o.auth.as_str() {
        "subscription" => true,
        "api-key" => false,
        "auto" => {
            if !o.api_key.is_empty() {
                false
            } else if has_active_subscription(o.account.as_deref(), store_override.as_ref()) {
                true
            } else {
                return Err("no credentials found: set GEMINI_API_KEY (or --api-key), or run `minimal-harness-agy login` to sign in with an AGY subscription account".into());
            }
        }
        other => return Err(format!("auth must be auto|subscription|api-key, got {}", other)),
    };
    let mut c = if use_subscription {
        let base_url = o.base_url.as_deref().unwrap_or(mh_provider_gemini::CLOUDCODE_BASE_URL);
        let mut sub = SubscriptionOAuth::new().with_account(o.account.clone()).with_proxy(o.llm_proxy.clone());
        if let Some(st) = store_override {
            sub = sub.with_store(st);
        }
        let mut c = Client::new(base_url, Auth::SubscriptionOAuthWith(sub), model);
        if let Some(ua) = &o.user_agent {
            c.user_agent = ua.clone();
        }
        c
    } else {
        if o.api_key.is_empty() {
            return Err("set GEMINI_API_KEY (or --api-key) to an AI Studio API key".into());
        }
        let base_url = o.base_url.as_deref().unwrap_or(mh_provider_gemini::DEFAULT_BASE_URL);
        let mut c = Client::new(base_url, Auth::ApiKey(o.api_key.clone()), model);
        c.user_agent = o.user_agent.clone().unwrap_or_else(|| format!("minimal-harness-agy/{} ({}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));
        c
    };
    c.transport = Box::new(HttpTransport { proxy: o.llm_proxy.clone(), timeout: Duration::from_secs(300) });
    c.dump = o.dump.clone();
    let wc = wire::WireCfg { fr_model: o.fr_model };
    c.body_hook = Some(Box::new(move |r| wire::body(r, wc)));
    c.keep_empty_sig = true;
    Ok(c)
}

fn client(o: &Opts, model: &str) -> Result<Client, String> {
    client_with_store(o, model, None)
}

/// The shared session configuration (connects the MCP servers, writes their schemas).
pub fn cfg(o: &Opts) -> Result<Cfg, String> {
    let llm: Arc<dyn Provider> = Arc::new(client(o, &o.model)?);
    let mut c = Cfg::new(llm, o.workdir.clone(), o.app_data_dir.clone());
    for (alias, m) in &o.aliases {
        c.models.push((alias.clone(), Arc::new(client(o, m)?)));
    }
    c.effort = o.effort.clone();
    c.compact_at = o.compact_at;
    c.skills = mh_harness_agy::prompt::load_skills(&o.skills_dir);
    c.mcp = mh_mcp::session(&o.mcp_config, o.llm_proxy.as_deref(), Vec::new());
    c.write_mcp_schemas();
    Ok(c)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str());
    match cmd {
        Some("exec") | Some("stdio") | Some("mcp") | Some("models") => {}
        Some(c) if mh_auth::cli::COMMANDS.contains(&c) => {
            let proxy = args.iter().position(|a| a == "--llm-proxy").and_then(|i| args.get(i + 1)).cloned();
            std::process::exit(mh_auth::cli::run(mh_auth::Provider::Agy, &args, proxy));
        }
        Some("version") | Some("--version") => {
            println!("minimal-harness-agy {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!("{}", HELP);
            println!("\n{}", mh_auth::cli::help(mh_auth::Provider::Agy));
            #[cfg(feature = "cua")]
            println!("{}", mh_cua::HELP);
            return;
        }
        _ => {
            eprintln!("{}", HELP);
            std::process::exit(2);
        }
    }
    let fail = |e: String| -> ! {
        eprintln!("minimal-harness-agy: {}", e);
        std::process::exit(2)
    };
    let (opts, prompt) = parse(&args[1..]).unwrap_or_else(|e| fail(e));
    let mode = args[0].as_str();
    if mode == "models" {
        let c = client(&opts, &opts.model).unwrap_or_else(|e| fail(e));
        match c.list_models() {
            Ok(ms) => ms.iter().for_each(|m| println!("{}", m)),
            Err(e) => {
                eprintln!("minimal-harness-agy: {}", e);
                std::process::exit(1)
            }
        }
        return;
    }
    exit_on_signal();
    #[cfg(feature = "cua")]
    mh_cua::register(&opts.cua_driver);
    if mode != "exec" {
        if !prompt.is_empty() {
            fail(format!("{} takes no prompt (unexpected {:?})", mode, prompt));
        }
        let c = cfg(&opts).unwrap_or_else(|e| fail(e));
        serve::run(mode, c);
        mh_tools::jobs::kill_all();
        std::process::exit(0);
    }
    if prompt.trim().is_empty() {
        fail("exec needs a prompt".into());
    }
    let c = cfg(&opts).unwrap_or_else(|e| fail(e));
    let ok = exec(c, &prompt);
    mh_tools::jobs::kill_all();
    std::process::exit(if ok { 0 } else { 1 });
}

fn line(j: &Json) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{}", j.to_string());
    let _ = o.flush();
}

/// One host turn's end, as the exec loop needs it.
struct Done {
    ok: bool,
    settled: bool,
    usage: [f64; 3],
    error: Option<String>,
}

/// Each prompt is a turn of one session; the next starts once the session has settled.
///
/// The session's own turns (the prompt's, then any `wake` turns subagents and background tasks
/// open) are folded into one `turn.started` / `turn.completed` per prompt, and `state` is left
/// out: the exec stream has the same shape as the other programs' (`mh_core::event`). `stdio` and
/// `mcp` keep the session events as they are.
fn exec(c: Cfg, prompt: &str) -> bool {
    for (name, e) in &c.mcp.failed {
        line(&Json::obj().with("type", "error").with("message", format!("MCP server {}: {}", name, e)));
    }
    let (tx, rx) = mpsc::channel::<Done>();
    let tx = Mutex::new(tx);
    let sink = Arc::new(move |j: Json| match j.str("type") {
        Some(t @ ("turn.completed" | "turn.failed")) => {
            let u = j.get("usage");
            let n = |k: &str| u.and_then(|u| u.num(k)).unwrap_or(0.0);
            let _ = tx.lock().unwrap().send(Done {
                ok: t == "turn.completed",
                settled: j.get("settled").and_then(|b| b.as_bool()).unwrap_or(true),
                usage: [n("input_tokens"), n("cached_input_tokens"), n("output_tokens")],
                error: j.get("error").and_then(|e| e.str("message")).map(String::from),
            });
        }
        Some("turn.started" | "state") => {}
        _ => line(&j),
    });
    let s: Arc<dyn Session> = match mh_harness_agy::session::start(c, Start::default(), sink) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("minimal-harness-agy: {}", e);
            return false;
        }
    };
    let info = s.info();
    line(&Json::obj().with("type", "session.started").with("session_id", s.id()).with("harness", HARNESS).with("model", info.str("model").unwrap_or("")));
    let failed = |e: String| line(&Json::obj().with("type", "turn.failed").with("error", Json::obj().with("message", e)));
    for (n, p) in prompt.split(" ;; ").enumerate() {
        line(&Json::obj().with("type", "turn.started").with("turn", n as u64 + 1));
        loop {
            match s.start_turn(p, &[], None) {
                Ok(_) => break,
                Err((BUSY, _)) => std::thread::sleep(Duration::from_millis(20)),
                Err((_, e)) => {
                    failed(e);
                    s.close();
                    return false;
                }
            }
        }
        let mut usage = [0.0; 3];
        let mut error: Option<String> = None;
        loop {
            match rx.recv() {
                Ok(d) => {
                    for (t, x) in usage.iter_mut().zip(d.usage) {
                        *t += x;
                    }
                    if !d.ok && error.is_none() {
                        error = Some(d.error.unwrap_or_default());
                    }
                    if d.settled && !s.busy() {
                        break;
                    }
                }
                Err(_) => {
                    error.get_or_insert_with(|| "session ended".into());
                    break;
                }
            }
        }
        if let Some(e) = error {
            failed(e);
            s.close();
            return false;
        }
        let u = |i: usize| usage[i] as u64;
        line(&Json::obj().with("type", "turn.completed").with("usage", Json::obj().with("input_tokens", u(0)).with("cached_input_tokens", u(1)).with("output_tokens", u(2))));
    }
    s.close();
    true
}

// C runtime: POSIX, and the Microsoft CRT on Windows (SIGINT 2, SIGTERM 15, SIGBREAK 21)
extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn _exit(code: i32) -> !;
}

extern "C" fn on_exit_signal(sig: i32) {
    mh_tools::jobs::kill_all();
    unsafe { _exit(128 + sig) }
}

/// Kill background shell process groups on SIGHUP/SIGINT/SIGTERM (Windows: Ctrl+C, Ctrl+Break).
fn exit_on_signal() {
    unsafe {
        for sig in if cfg!(windows) { [2, 15, 21] } else { [1, 2, 15] } {
            signal(sig, on_exit_signal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Opts {
        Opts {
            auth: "auto".into(),
            account: None,
            base_url: None,
            api_key: String::new(),
            model: "gemini-4-neon".into(),
            aliases: Vec::new(),
            llm_proxy: None,
            user_agent: None,
            dump: None,
            workdir: PathBuf::from("."),
            effort: "medium".into(),
            compact_at: mh_harness_agy::DEFAULT_COMPACT_AT,
            app_data_dir: PathBuf::from("."),
            skills_dir: PathBuf::from("."),
            mcp_config: "off".into(),
            fr_model: false,
            #[cfg(feature = "cua")]
            cua_driver: mh_cua::DEFAULT.into(),
        }
    }

    fn temp_store(tag: &str) -> mh_auth::Store {
        let dir = std::env::temp_dir().join(format!("mh-agy-cli-test-{}-{:x}", tag, mh_core::util::rand64()));
        std::fs::create_dir_all(&dir).unwrap();
        mh_auth::Store::new(dir)
    }

    fn save_active_agy(store: &mh_auth::Store, id: &str) {
        let acct = mh_auth::Account {
            id: id.into(),
            provider: mh_auth::Provider::Agy,
            email: Some(id.into()),
            name: None,
            account_id: None,
            plan: Some("Antigravity".into()),
            access_token: "ya29.tok".into(),
            refresh_token: Some("rt".into()),
            id_token: None,
            expires_at: 2_000_000_000,
            scopes: vec!["openid".into()],
            status: mh_auth::AccountStatus::Active,
            saved_at: 1_700_000_000,
        };
        store.save(&acct).unwrap();
        store.set_active(&acct.id).unwrap();
    }

    #[test]
    fn auto_prefers_api_key_then_subscription_then_errors() {
        let store = temp_store("auto");
        save_active_agy(&store, "bob@example.com");

        // With api_key -> ApiKey mode + public base URL + minimal-harness-agy UA.
        let mut o = opts();
        o.api_key = "AIzaTest".into();
        let c = client_with_store(&o, "gemini-4-neon", Some(store.clone())).unwrap();
        assert!(matches!(c.auth, Auth::ApiKey(_)));
        assert_eq!(c.base_url, mh_provider_gemini::DEFAULT_BASE_URL);
        assert!(c.user_agent.starts_with("minimal-harness-agy/"));

        // Without api_key, with active AGY account -> SubscriptionOAuth + Cloud Code URL + antigravity UA.
        let o2 = opts();
        let c2 = client_with_store(&o2, "gemini-4-neon", Some(store.clone())).unwrap();
        assert!(c2.auth.is_subscription());
        assert_eq!(c2.base_url, mh_provider_gemini::CLOUDCODE_BASE_URL);
        assert!(c2.user_agent.contains("antigravity"));

        // Without api_key and without any saved account -> clear error mentioning both options.
        let empty = temp_store("empty");
        let err = client_with_store(&o2, "gemini-4-neon", Some(empty.clone())).err().unwrap();
        assert!(err.contains("GEMINI_API_KEY") && err.contains("minimal-harness-agy login"), "{}", err);

        let _ = std::fs::remove_dir_all(&store.dir);
        let _ = std::fs::remove_dir_all(&empty.dir);
    }

    #[test]
    fn explicit_subscription_and_overrides() {
        let mut o = opts();
        o.auth = "subscription".into();
        o.account = Some("bob@example.com".into());
        o.base_url = Some("http://127.0.0.1:8080".into());
        o.user_agent = Some("custom-antigravity/2.0".into());
        let c = client_with_store(&o, "gemini-4-neon", None).unwrap();
        assert!(c.auth.is_subscription());
        assert_eq!(c.base_url, "http://127.0.0.1:8080");
        assert_eq!(c.user_agent, "custom-antigravity/2.0");
    }

    #[test]
    fn explicit_api_key_requires_key() {
        let mut o = opts();
        o.auth = "api-key".into();
        let err = client_with_store(&o, "gemini-4-neon", None).err().unwrap();
        assert!(err.contains("GEMINI_API_KEY"), "{}", err);
    }
}
