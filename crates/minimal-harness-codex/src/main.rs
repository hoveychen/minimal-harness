//! `minimal-harness-codex`: the codex-like harness on the Responses API, headless.
//!
//! `exec [flags] "prompt"` runs the prompt to completion and prints the event stream on stdout,
//! one JSON object per line (`mh_core::event`); prompts chain with ` ;; `. Exit status: 0 when
//! every turn completed, 1 when one failed, 2 on bad usage.
//! `stdio [flags]`: long-lived JSON-RPC 2.0 session server (`docs/stdio-protocol.md`);
//! `mcp [flags]`: MCP server (crate `mh-headless`).
//! `login | accounts | models | refresh | logout`: the ChatGPT plan accounts (`mh_siwc::cli`).

use mh_core::event::Mapper;
use mh_core::json::Json;
use mh_core::rpc::Out as RpcOut;
use mh_core::session::Factory;
use mh_harness_codex::session::{self, HARNESS};
use mh_harness_codex::wire::{ApiKey, Backend, ChatGpt};
use mh_harness_codex::{agent, Agent, Config};
use mh_headless::Host;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const NAME: &str = "minimal-harness-codex";

const HELP: &str = "minimal-harness-codex exec [flags] \"prompt\"   (chain prompts with \" ;; \")
minimal-harness-codex stdio [flags]   long-lived JSON-RPC 2.0 session server on stdin/stdout
minimal-harness-codex mcp [flags]     MCP server (stdio): tools run, reply
minimal-harness-codex version

Prints one JSON event per line on stdout (session.started, turn.started, item.*, usage, ..., turn.completed|turn.failed).

Provider:
  --provider P          openai (API key, default) | chatgpt | codex (Codex subscription)  env MH_PROVIDER
  --base-url URL        default https://api.openai.com/v1 (openai) or https://chatgpt.com/backend-api/codex (chatgpt/codex)  env OPENAI_BASE_URL / MH_CODEX_BASE_URL
  --api-key KEY                                                                  env OPENAI_API_KEY
  --account ID          saved Codex account (id/email/account_id)                env MH_CHATGPT_ACCOUNT / MH_CODEX_ACCOUNT
  --model M             default gpt-6.3-astra                                    env MH_MODEL
  --llm-proxy URL       forward proxy for model traffic                          env MH_LLM_PROXY
  --user-agent UA       override HTTP User-Agent header                          env MH_USER_AGENT
  --dump-requests FILE  append every request body (JSONL)                        env MH_DUMP_REQUESTS
Harness:
  --workdir DIR         default the current directory                            env MH_WORKDIR
  --effort E            none|minimal|low|medium|high|xhigh (off=none, max=xhigh); default: the model's   env MH_EFFORT
  --context-window N    override the model's context window (compaction at 90%)  env MH_CONTEXT_WINDOW
  --codex-home DIR      default ~/.codex (only AGENTS.md is read)                env CODEX_HOME
  --mcp-config FILE|URL mcpServers JSON (default off)                       env MH_MCP_CONFIG";

struct Opts {
    chatgpt: bool,
    base_url: Option<String>,
    openai_base_url: Option<String>,
    api_key: String,
    account: Option<String>,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
    mcp_config: String,
    #[cfg(feature = "cua")]
    cua_driver: String,
    cfg: Config,
}

fn parse(args: &[String]) -> Result<(Opts, String), String> {
    let mut o = Opts {
        chatgpt: false,
        base_url: None,
        openai_base_url: None,
        api_key: String::new(),
        account: None,
        llm_proxy: None,
        user_agent: None,
        dump: None,
        mcp_config: "off".into(),
        #[cfg(feature = "cua")]
        cua_driver: mh_cua::DEFAULT.into(),
        cfg: Config::default(),
    };
    let mut kv: Vec<(String, String)> = Vec::new();
    for (env, key) in [
        ("MH_PROVIDER", "provider"),
        ("OPENAI_BASE_URL", "openai_base_url"),
        ("OPENAI_API_KEY", "api_key"),
        ("MH_CHATGPT_ACCOUNT", "account"),
        ("MH_CODEX_ACCOUNT", "account"),
        ("MH_MODEL", "model"),
        ("MH_LLM_PROXY", "llm_proxy"),
        ("MH_USER_AGENT", "user_agent"),
        ("MH_DUMP_REQUESTS", "dump_requests"),
        ("MH_WORKDIR", "workdir"),
        ("MH_EFFORT", "effort"),
        ("MH_CONTEXT_WINDOW", "context_window"),
        ("CODEX_HOME", "codex_home"),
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
    let c = &mut o.cfg;
    for (k, v) in kv {
        match k.as_str() {
            "provider" => {
                o.chatgpt = match v.as_str() {
                    "openai" | "api-key" => false,
                    "chatgpt" | "codex" => true,
                    _ => return Err(format!("unknown provider {} (openai | chatgpt | codex)", v)),
                }
            }
            "base_url" => o.base_url = opt(v),
            "openai_base_url" => o.openai_base_url = opt(v),
            "api_key" => o.api_key = v,
            "account" => o.account = opt(v),
            "model" => c.model = v,
            "llm_proxy" => o.llm_proxy = opt(v),
            "user_agent" => o.user_agent = opt(v),
            "dump_requests" => o.dump = opt(v),
            "workdir" => c.workdir = PathBuf::from(v),
            "effort" => {
                agent::effort_name(&v)?;
                c.effort = Some(v);
            }
            "context_window" => c.context_window = Some(v.parse().map_err(|_| format!("bad context_window: {}", v))?),
            "codex_home" => c.codex_home = PathBuf::from(v),
            "mcp_config" => o.mcp_config = v,
            #[cfg(feature = "cua")]
            "cua_driver" => o.cua_driver = v,
            _ => return Err(format!("unknown option --{}", k.replace('_', "-"))),
        }
    }
    c.workdir = std::fs::canonicalize(&c.workdir).map_err(|e| format!("workdir {}: {}", c.workdir.display(), e))?;
    Ok((o, rest.join(" ")))
}

fn backend(o: &Opts) -> Result<Arc<dyn Backend>, String> {
    if o.chatgpt {
        let siwc = match &o.base_url {
            Some(url) => mh_siwc::cli::open_with_base_url(o.llm_proxy.clone(), o.user_agent.clone(), Some(url.clone()))?,
            None => mh_siwc::cli::open_with(o.llm_proxy.clone(), o.user_agent.clone())?,
        };
        return Ok(Arc::new(ChatGpt { siwc, account: o.account.clone(), dump: o.dump.clone() }));
    }
    if o.api_key.is_empty() {
        return Err("missing OpenAI API key: set OPENAI_API_KEY or --api-key (or --provider chatgpt|codex)".into());
    }
    let base_url = o
        .base_url
        .clone()
        .or_else(|| o.openai_base_url.clone())
        .unwrap_or_else(|| "https://api.openai.com/v1".into());
    Ok(Arc::new(ApiKey { base_url, api_key: o.api_key.clone(), proxy: o.llm_proxy.clone(), dump: o.dump.clone(), user_agent: o.user_agent.clone() }))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(c) = args.first() {
        if mh_siwc::cli::COMMANDS.contains(&c.as_str()) {
            let proxy = std::env::var("MH_LLM_PROXY").ok().filter(|v| !v.is_empty() && v != "none");
            std::process::exit(mh_siwc::cli::run(&args, proxy));
        }
    }
    match args.first().map(|s| s.as_str()) {
        Some("exec") | Some("stdio") | Some("mcp") => {}
        Some("version") | Some("--version") => {
            println!("{} {}", NAME, env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!("{}", HELP);
            #[cfg(feature = "cua")]
            println!("{}", mh_cua::HELP);
            println!("{}", mh_siwc::cli::HELP);
            return;
        }
        _ => {
            eprintln!("{}", HELP);
            std::process::exit(2);
        }
    }
    let fail = |e: String| -> ! {
        eprintln!("{}: {}", NAME, e);
        std::process::exit(2)
    };
    let (mut opts, prompt) = parse(&args[1..]).unwrap_or_else(|e| fail(e));
    let be = backend(&opts).unwrap_or_else(|e| fail(e));
    let mode = args[0].as_str();
    if mode == "exec" && prompt.trim().is_empty() {
        fail("exec needs a prompt".into());
    }
    #[cfg(feature = "cua")]
    mh_cua::register(&opts.cua_driver);
    // the server set is fixed for the process (every session shares it)
    opts.cfg.mcp = mh_mcp::session(&opts.mcp_config, opts.llm_proxy.as_deref(), Vec::new());
    if mode != "exec" {
        if !prompt.is_empty() {
            fail(format!("{} takes no prompt (unexpected {:?})", mode, prompt));
        }
        let info = Json::obj().with("name", NAME).with("version", env!("CARGO_PKG_VERSION")).with("harness", HARNESS).with("model", opts.cfg.model.as_str());
        let cfg = opts.cfg;
        let factory: Arc<Factory> = Arc::new(move |st, sink| session::start(cfg.clone(), be.clone(), st, sink));
        let host = Host { info, factory };
        let out = Arc::new(RpcOut::stdout());
        let input = std::io::stdin().lock();
        if mode == "mcp" {
            mh_headless::mcp::serve(host, input, out);
        } else {
            mh_headless::stdio::serve(host, input, out);
        }
        std::process::exit(0);
    }
    let ok = exec(opts.cfg, be, &prompt);
    std::process::exit(if ok { 0 } else { 1 });
}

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

fn exec(cfg: Config, be: Arc<dyn Backend>, prompt: &str) -> bool {
    let id = mh_harness_codex::ids::v7();
    let mut out = Out { mapper: Mapper::new() };
    for (name, e) in &cfg.mcp.failed {
        out.line(&Json::obj().with("type", "error").with("message", format!("MCP server {}: {}", name, e)));
    }
    out.line(&Json::obj().with("type", "session.started").with("session_id", id.as_str()).with("harness", HARNESS).with("model", cfg.model.as_str()));
    let mut a = Agent::new(cfg, be, &id);
    let abort = AtomicBool::new(false);
    let mut ok = true;
    for (n, p) in prompt.split(" ;; ").enumerate() {
        out.line(&Json::obj().with("type", "turn.started").with("turn", n as u64 + 1));
        let before = a.totals;
        let r = a.turn(vec![mh_harness_codex::wire::input_text(p)], &abort, &mut |e| out.internal(&e));
        out.flush();
        match r {
            Ok(()) => {
                let t = a.totals;
                let usage = Json::obj().with("input_tokens", t.prompt - before.prompt).with("cached_input_tokens", t.cache_hit - before.cache_hit).with("output_tokens", t.output - before.output);
                out.line(&Json::obj().with("type", "turn.completed").with("usage", usage));
            }
            Err(e) => {
                out.line(&Json::obj().with("type", "turn.failed").with("error", Json::obj().with("message", e)));
                ok = false;
                break;
            }
        }
    }
    a.code_mode.terminate_all();
    a.exec.close();
    ok
}
