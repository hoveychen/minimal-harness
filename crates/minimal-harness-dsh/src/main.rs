//! `minimal-harness-dsh`: the dsh-like harness on DeepSeek's official API, headless.
//!
//! `exec [flags] "prompt"` runs the prompt to completion and prints the event stream on stdout,
//! one JSON object per line (codex `exec --json` style, see `mh_core::event`). Several prompts can
//! be chained in one session with ` ;; `. Exit status: 0 when every turn completed, 1 when one
//! failed (its `turn.failed` line says why), 2 on bad usage.
//!
//! `stdio [flags]`: a long-lived JSON-RPC 2.0 session server on stdin/stdout
//! (`docs/stdio-protocol.md`); `mcp [flags]`: an MCP server whose `run` / `reply` tools hand a task to
//! the harness (`serve.rs`, crate `mh-headless`).

mod serve;

#[cfg(feature = "chatgpt")]
mod chatgpt;

use mh_core::event::Mapper;
use mh_core::json::Json;
use mh_core::provider::Provider;
use mh_harness_dsh::{subagent, Agent, Config};
use mh_provider::deepseek::{Client, Protocol};
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub(crate) const HARNESS: &str = "dsh";

const HELP: &str = "minimal-harness-dsh exec [flags] \"prompt\"   (chain prompts with \" ;; \")
minimal-harness-dsh stdio [flags]   long-lived JSON-RPC 2.0 session server on stdin/stdout
minimal-harness-dsh mcp [flags]     MCP server (stdio): tools run, reply
minimal-harness-dsh version

Prints one JSON event per line on stdout (session.started, turn.started, item.*, usage, ..., turn.completed|turn.failed).

Provider (DeepSeek official API):
  --base-url URL        default https://api.deepseek.com/anthropic   env DEEPSEEK_BASE_URL
  --api-key KEY                                                     env DEEPSEEK_API_KEY
  --model M             default deepseek-flash                      env MH_MODEL
  --protocol P          messages | chat                             env MH_PROTOCOL
  --llm-proxy URL       forward proxy for model traffic             env MH_LLM_PROXY
  --user-agent UA       override HTTP User-Agent header             env MH_USER_AGENT
  --dump-requests FILE  append every request body (JSONL)           env MH_DUMP_REQUESTS
Harness:
  --workdir DIR         default the current directory               env MH_WORKDIR
  --effort E            off | low | high | max (default high)       env MH_EFFORT
  --max-tokens N        default 256000                              env MH_MAX_TOKENS
  --context-window N    default 1000000                             env MH_CONTEXT_WINDOW
  --proxy URL           forward proxy for web_fetch                 env MH_PROXY
  --mcp-config FILE|URL mcpServers JSON (default off)               env MH_MCP_CONFIG
  --image-budget N      base64 image bytes kept per request         env MH_IMAGE_BUDGET
  --plan                start in plan mode (exec)";

pub(crate) struct Opts {
    plan: bool,
    base_url: String,
    api_key: String,
    model: String,
    protocol: Protocol,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
    #[cfg(feature = "chatgpt")]
    sel: chatgpt::Sel,
    #[cfg(feature = "cua")]
    cua_driver: String,
    cfg: Config,
}

fn parse(args: &[String]) -> Result<(Opts, String), String> {
    let mut o = Opts {
        plan: false,
        base_url: "https://api.deepseek.com/anthropic".into(),
        api_key: String::new(),
        // with the chatgpt feature the default depends on the provider (set after parsing)
        model: if cfg!(feature = "chatgpt") { String::new() } else { "deepseek-flash".into() },
        protocol: Protocol::Messages,
        llm_proxy: None,
        user_agent: None,
        dump: None,
        #[cfg(feature = "chatgpt")]
        sel: chatgpt::Sel::default(),
        #[cfg(feature = "cua")]
        cua_driver: mh_cua::DEFAULT.into(),
        cfg: Config::default(),
    };
    let mut kv: Vec<(String, String)> = Vec::new();
    for (env, key) in [
        ("DEEPSEEK_BASE_URL", "base_url"),
        ("DEEPSEEK_API_KEY", "api_key"),
        ("MH_BASE_URL", "base_url"),
        ("MH_API_KEY", "api_key"),
        ("MH_MODEL", "model"),
        ("MH_PROTOCOL", "protocol"),
        ("MH_LLM_PROXY", "llm_proxy"),
        ("MH_USER_AGENT", "user_agent"),
        ("MH_DUMP_REQUESTS", "dump_requests"),
        ("MH_WORKDIR", "workdir"),
        ("MH_EFFORT", "effort"),
        ("MH_MAX_TOKENS", "max_tokens"),
        ("MH_CONTEXT_WINDOW", "context_window"),
        ("MH_PROXY", "proxy"),
        ("MH_MCP_CONFIG", "mcp_config"),
        ("MH_IMAGE_BUDGET", "image_budget"),
    ] {
        if let Ok(v) = std::env::var(env) {
            kv.push((key.into(), v));
        }
    }
    #[cfg(feature = "cua")]
    if let Ok(v) = std::env::var("MH_CUA_DRIVER") {
        kv.push(("cua_driver".into(), v));
    }
    #[cfg(feature = "chatgpt")]
    for (env, key) in chatgpt::ENV {
        if let Ok(v) = std::env::var(env) {
            kv.insert(0, (key.into(), v));
        }
    }
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.strip_prefix("--") {
            Some("plan") => o.plan = true,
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
    let num = |k: &str, v: &str| v.parse::<u64>().map_err(|_| format!("bad {}: {}", k, v));
    let c = &mut o.cfg;
    for (k, v) in kv {
        match k.as_str() {
            "base_url" => o.base_url = v,
            "api_key" => o.api_key = v,
            "model" => o.model = v,
            "protocol" => {
                o.protocol = match v.as_str() {
                    "messages" | "anthropic" => Protocol::Messages,
                    #[cfg(feature = "chat")]
                    "chat" | "openai" => Protocol::Chat,
                    _ => return Err(format!("unknown protocol {}", v)),
                }
            }
            "llm_proxy" => o.llm_proxy = opt(v),
            "user_agent" => o.user_agent = opt(v),
            "dump_requests" => o.dump = opt(v),
            "workdir" => c.workdir = std::path::PathBuf::from(v),
            "effort" => c.effort = v,
            "max_tokens" => c.max_tokens = num(&k, &v)?,
            "context_window" => c.context_window = num(&k, &v)?,
            "proxy" => c.proxy = opt(v),
            "mcp_config" => c.mcp_config = v,
            "image_budget" => c.image_budget = num(&k, &v)?,
            #[cfg(feature = "cua")]
            "cua_driver" => o.cua_driver = v,
            #[cfg(feature = "chatgpt")]
            _ if o.sel.take(&k, &v)? => {}
            _ => return Err(format!("unknown option --{}", k.replace('_', "-"))),
        }
    }
    if !mh_harness_dsh::config::EFFORTS.contains(&c.effort.as_str()) {
        return Err(format!("effort must be off|low|high|max, got {}", c.effort));
    }
    c.workdir = mh_harness_dsh::config::canonical_dir(&c.workdir).map_err(|e| format!("workdir {}: {}", c.workdir.display(), e))?;
    #[cfg(feature = "chatgpt")]
    if o.model.is_empty() && !o.sel.chatgpt {
        o.model = "deepseek-flash".into();
    }
    let prompt = rest.join(" ");
    Ok((o, prompt))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "chatgpt")]
    if let Some(code) = chatgpt::subcommand(&args) {
        std::process::exit(code);
    }
    match args.first().map(|s| s.as_str()) {
        Some("exec") | Some("stdio") | Some("mcp") => {}
        Some("version") | Some("--version") => {
            println!("minimal-harness-dsh {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!("{}", HELP);
            #[cfg(feature = "chatgpt")]
            println!("{}\n{}", chatgpt::HELP, mh_siwc::cli::HELP);
            #[cfg(feature = "cua")]
            println!("{}", mh_cua::HELP);
            return;
        }
        _ => {
            eprintln!("{}", HELP);
            std::process::exit(2);
        }
    }
    let (opts, prompt) = match parse(&args[1..]) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("minimal-harness-dsh: {}", e);
            std::process::exit(2);
        }
    };
    exit_on_signal();
    #[cfg(feature = "cua")]
    mh_cua::register(&opts.cua_driver);
    let mode = args[0].as_str();
    if mode != "exec" {
        if !prompt.is_empty() {
            eprintln!("minimal-harness-dsh: {} takes no prompt (unexpected {:?})", mode, prompt);
            std::process::exit(2);
        }
        serve::run(mode, opts);
        mh_tools::jobs::kill_all();
        mh_tools::attach::cleanup();
        std::process::exit(0);
    }
    if prompt.trim().is_empty() {
        eprintln!("minimal-harness-dsh: exec needs a prompt");
        std::process::exit(2);
    }
    let llm = match provider(&opts) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("minimal-harness-dsh: {}", e);
            std::process::exit(2);
        }
    };
    let ok = exec(opts, llm, &prompt);
    mh_tools::jobs::kill_all();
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

#[cfg(feature = "chatgpt")]
const MISSING_KEY: &str = "missing DeepSeek API key: set DEEPSEEK_API_KEY or --api-key (or --provider chatgpt)";
#[cfg(not(feature = "chatgpt"))]
const MISSING_KEY: &str = "missing DeepSeek API key: set DEEPSEEK_API_KEY or --api-key";

/// The provider the flags select (checked before any request: a missing key is a usage error).
pub(crate) fn provider(o: &Opts) -> Result<Arc<dyn Provider>, String> {
    #[cfg(feature = "chatgpt")]
    if let Some(p) = chatgpt::build(&o.sel, &o.model, o.llm_proxy.clone(), o.user_agent.clone(), o.dump.clone()) {
        return p;
    }
    if o.api_key.is_empty() {
        return Err(MISSING_KEY.into());
    }
    let mut client = Client::new(o.protocol, &o.base_url, &o.api_key, &o.model);
    client.proxy = o.llm_proxy.clone();
    if let Some(ua) = &o.user_agent {
        client.user_agent = ua.clone();
    }
    client.dump = o.dump.clone();
    Ok(Arc::new(client))
}

fn exec(o: Opts, llm: Arc<dyn Provider>, prompt: &str) -> bool {
    let plan = o.plan;
    let id = mh_harness_dsh::agent::new_session_id();
    let out = Arc::new(Mutex::new(Out { mapper: Mapper::new() }));
    out.lock().unwrap().line(&Json::obj().with("type", "session.started").with("session_id", id.as_str()).with("harness", HARNESS).with("model", llm.model()));
    let mut a = Agent::new(o.cfg, llm, &id);
    if plan {
        // before any request: no narration; exec has no one to answer plan reviews
        a.ctx.plan.set(true, false);
    }
    for (name, e) in &a.ctx.mcp.failed {
        out.lock().unwrap().line(&Json::obj().with("type", "error").with("message", format!("MCP server {}: {}", name, e)));
    }
    // subagent events arrive on their own threads, tagged with the agent id
    let tree = subagent::Tree::new();
    tree.attach_root(&mut a);
    {
        let out = out.clone();
        tree.set_sink(Arc::new(move |e: Json| out.lock().unwrap().internal(&e)));
    }
    let abort = AtomicBool::new(false);
    let mut on = |e: Json| out.lock().unwrap().internal(&e);
    let mut ok = true;
    for (n, p) in prompt.split(" ;; ").enumerate() {
        out.lock().unwrap().line(&Json::obj().with("type", "turn.started").with("turn", n as u64 + 1));
        let before = (a.totals.prompt, a.totals.cache_hit, a.totals.output);
        let r = (|| -> Result<(), String> {
            a.turn(p, &abort, &mut on)?;
            loop {
                // as dsh headless: stay until delegated children settle; their notices open turns
                while tree.any_running() || (!tree.nodes().is_empty() && a.ctx.jobs.has_notices()) {
                    if a.ctx.jobs.has_notices() {
                        a.wake(&abort, &mut on)?;
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
                // an active, armed goal keeps the session going round after round
                match a.goal_round(&abort, &mut on) {
                    Some(r) => r?,
                    None => break,
                }
            }
            Ok(())
        })();
        let mut w = out.lock().unwrap();
        w.flush();
        match r {
            Ok(()) => {
                let t = &a.totals;
                let usage = Json::obj().with("input_tokens", t.prompt - before.0).with("cached_input_tokens", t.cache_hit - before.1).with("output_tokens", t.output - before.2);
                w.line(&Json::obj().with("type", "turn.completed").with("usage", usage));
            }
            Err(e) => {
                w.line(&Json::obj().with("type", "turn.failed").with("error", Json::obj().with("message", e)));
                ok = false;
                break;
            }
        }
    }
    tree.teardown();
    a.ctx.jobs.teardown();
    ok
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
