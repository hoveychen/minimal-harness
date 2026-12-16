//! `minimal-harness-gemini`: the gemini-cli-like harness on the Gemini API (AI Studio key), headless.
//!
//! `exec [flags] "prompt"` runs the prompt to completion and prints the event stream on stdout,
//! one JSON object per line (codex `exec --json` style, see `mh_core::event`). Several prompts can
//! be chained in one session with ` ;; `. Exit status: 0 when every turn completed, 1 when one
//! failed (its `turn.failed` line says why), 2 on bad usage.
//! `models` lists the model ids the key can use (`models.list`).

use mh_core::event::Mapper;
use mh_core::json::Json;
use mh_core::provider::Provider;
use mh_harness_gemini::{agent, Agent, Config};
use mh_provider_gemini::{Auth, Client, HttpTransport};
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

const HARNESS: &str = "gemini";

const HELP: &str = "minimal-harness-gemini exec [flags] \"prompt\"   (chain prompts with \" ;; \")
minimal-harness-gemini models [flags]            list model ids usable with the key
minimal-harness-gemini version

Prints one JSON event per line on stdout (session.started, turn.started, item.*, usage, ..., turn.completed|turn.failed).

Provider (Gemini API):
  --base-url URL        default https://generativelanguage.googleapis.com   env GOOGLE_GEMINI_BASE_URL
  --api-key KEY         AI Studio API key                                  env GEMINI_API_KEY
  --auth A              api-key (default) | vertex | subscription  (only api-key is implemented)
  --model M             default gemini-4-neon                              env MH_MODEL
  --llm-proxy URL       forward proxy for model traffic                    env MH_LLM_PROXY
  --user-agent UA       override HTTP User-Agent header                    env MH_USER_AGENT
  --dump-requests FILE  append every request body (JSONL)                  env MH_DUMP_REQUESTS
Harness:
  --workdir DIR         default the current directory                      env MH_WORKDIR
  --effort E            off | low | high | max (default high)              env MH_EFFORT
  --context-window N    default 1048576                                    env MH_CONTEXT_WINDOW
  --gemini-home DIR     default ~/.gemini (GEMINI.md, project temp dir)    env MH_GEMINI_HOME";

struct Opts {
    base_url: String,
    api_key: String,
    auth: String,
    model: String,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
    #[cfg(feature = "cua")]
    cua_driver: String,
    cfg: Config,
}

fn parse(args: &[String]) -> Result<(Opts, String), String> {
    let mut o = Opts { base_url: mh_provider_gemini::DEFAULT_BASE_URL.into(), api_key: String::new(), auth: "api-key".into(), model: "gemini-4-neon".into(), llm_proxy: None, user_agent: None, dump: None, #[cfg(feature = "cua")] cua_driver: mh_cua::DEFAULT.into(), cfg: Config::default() };
    let mut kv: Vec<(String, String)> = Vec::new();
    for (env, key) in [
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
        ("MH_CONTEXT_WINDOW", "context_window"),
        ("MH_GEMINI_HOME", "gemini_home"),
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
    let c = &mut o.cfg;
    for (k, v) in kv {
        match k.as_str() {
            "base_url" => o.base_url = v,
            "api_key" => o.api_key = v,
            "auth" => o.auth = v,
            "model" => o.model = v,
            "llm_proxy" => o.llm_proxy = opt(v),
            "user_agent" => o.user_agent = opt(v),
            "dump_requests" => o.dump = opt(v),
            "workdir" => c.workdir = std::path::PathBuf::from(v),
            "effort" => c.effort = v,
            "context_window" => c.context_window = v.parse().map_err(|_| format!("bad context_window: {}", v))?,
            "gemini_home" => c.gemini_home = std::path::PathBuf::from(v),
            #[cfg(feature = "cua")]
            "cua_driver" => o.cua_driver = v,
            _ => return Err(format!("unknown option --{}", k.replace('_', "-"))),
        }
    }
    if !["off", "low", "high", "max"].contains(&c.effort.as_str()) {
        return Err(format!("effort must be off|low|high|max, got {}", c.effort));
    }
    c.workdir = std::fs::canonicalize(&c.workdir).map_err(|e| format!("workdir {}: {}", c.workdir.display(), e))?;
    Ok((o, rest.join(" ")))
}

fn client(o: &Opts) -> Result<Client, String> {
    let auth = match o.auth.as_str() {
        "api-key" | "gemini-api-key" => {
            if o.api_key.is_empty() {
                return Err("When using Gemini API, you must specify the GEMINI_API_KEY environment variable (or --api-key).".into());
            }
            Auth::ApiKey(o.api_key.clone())
        }
        "vertex" | "vertex-ai" => Auth::Vertex { project: std::env::var("GOOGLE_CLOUD_PROJECT").unwrap_or_default(), location: std::env::var("GOOGLE_CLOUD_LOCATION").unwrap_or_default() },
        "subscription" | "ultra" | "oauth" => Auth::SubscriptionOAuth,
        a => return Err(format!("unknown auth {}", a)),
    };
    let mut c = Client::new(&o.base_url, auth, &o.model);
    if let Some(ua) = &o.user_agent {
        c.user_agent = ua.clone();
    }
    c.transport = Box::new(HttpTransport { proxy: o.llm_proxy.clone(), timeout: Duration::from_secs(300) });
    c.dump = o.dump.clone();
    Ok(c)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str());
    match cmd {
        Some("exec") | Some("models") => {}
        Some("version") | Some("--version") => {
            println!("minimal-harness-gemini {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!("{}", HELP);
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
        eprintln!("minimal-harness-gemini: {}", e);
        std::process::exit(2)
    };
    let (opts, prompt) = parse(&args[1..]).unwrap_or_else(|e| fail(e));
    let c = client(&opts).unwrap_or_else(|e| fail(e));
    if cmd == Some("models") {
        match c.list_models() {
            Ok(ms) => ms.iter().for_each(|m| println!("{}", m)),
            Err(e) => {
                eprintln!("minimal-harness-gemini: {}", e);
                std::process::exit(1)
            }
        }
        return;
    }
    if prompt.trim().is_empty() {
        fail("exec needs a prompt".into());
    }
    #[cfg(feature = "cua")]
    mh_cua::register(&opts.cua_driver);
    let ok = exec(opts.cfg, Arc::new(c), &prompt);
    std::process::exit(if ok { 0 } else { 1 });
}

/// The stdout side: internal events -> public JSONL lines.
struct Out {
    mapper: Mapper,
}

impl Out {
    fn line(&self, j: &Json) {
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "{}", j.to_string());
        let _ = o.flush();
    }
    fn internal(&mut self, e: &Json) {
        for j in self.mapper.map(e) {
            self.line(&j);
        }
    }
    fn flush(&mut self) {
        for j in self.mapper.flush() {
            self.line(&j);
        }
    }
}

fn exec(cfg: Config, llm: Arc<dyn Provider>, prompt: &str) -> bool {
    let id = agent::new_session_id();
    let mut out = Out { mapper: Mapper::new() };
    out.line(&Json::obj().with("type", "session.started").with("session_id", id.as_str()).with("harness", HARNESS).with("model", llm.model()));
    let mut a = Agent::new(cfg, llm, &id);
    let abort = AtomicBool::new(false);
    let mut ok = true;
    for (n, p) in prompt.split(" ;; ").enumerate() {
        out.line(&Json::obj().with("type", "turn.started").with("turn", n as u64 + 1));
        let before = (a.totals.prompt, a.totals.cache_hit, a.totals.output);
        let r = a.turn(p, &abort, &mut |e| out.internal(&e));
        out.flush();
        match r {
            Ok(()) => {
                let t = &a.totals;
                let usage = Json::obj().with("input_tokens", t.prompt - before.0).with("cached_input_tokens", t.cache_hit - before.1).with("output_tokens", t.output - before.2);
                out.line(&Json::obj().with("type", "turn.completed").with("usage", usage));
            }
            Err(e) => {
                out.line(&Json::obj().with("type", "turn.failed").with("error", Json::obj().with("message", e)));
                ok = false;
                break;
            }
        }
    }
    ok
}
