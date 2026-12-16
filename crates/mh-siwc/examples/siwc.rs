//! Manual driver for mh-siwc, on mh-core's HTTP/TLS client (env MH_LLM_PROXY for a forward proxy).
//!
//!   cargo run -p mh-siwc --example siwc -- login [--no-browser] [--manual]
//!   cargo run -p mh-siwc --example siwc -- accounts [use <ID|EMAIL>] | models | refresh | logout
//!   cargo run -p mh-siwc --example siwc -- selftest
//!   cargo run -p mh-siwc --example siwc -- ask [--model <slug>] <prompt…>
//!
//! The binaries offer the same account subcommands (`minimal-harness-codex login`, `minimal-harness-dsh login`, …).

use mh_siwc::json::Json;
use mh_siwc::{cli, responses};
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let proxy = std::env::var("MH_LLM_PROXY").ok().filter(|v| !v.is_empty());
    let res: mh_siwc::Result<()> = match args.first().map(|s| s.as_str()) {
        Some(c) if cli::COMMANDS.contains(&c) => std::process::exit(cli::run(&args, proxy)),
        Some("selftest") => (|| {
            let siwc = cli::open(proxy.clone()).map_err(|e| mh_siwc::Error::new("config", e))?;
            println!("base_url: {}", siwc.base_url);
            println!("storage dir: {}", siwc.store.dir.display());
            let accounts = siwc.store.list().map_err(mh_siwc::Error::from)?;
            println!("saved accounts: {}", accounts.len());
            Ok(())
        })(),
        Some("ask") => (|| {
            let siwc = cli::open(proxy.clone()).map_err(|e| mh_siwc::Error::new("config", e))?;
            let mut model = None;
            let mut prompt = Vec::new();
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                if a == "--model" {
                    model = it.next().cloned();
                } else {
                    prompt.push(a.as_str());
                }
            }
            let model = match model {
                Some(m) => m,
                None => siwc
                    .models(None)?
                    .first()
                    .map(|m| m.slug.clone())
                    .ok_or_else(|| mh_siwc::Error::new("no_models", "model list is empty"))?,
            };
            let input = Json::Arr(vec![Json::obj().with("role", "user").with("content", prompt.join(" "))]);
            let body = responses::request_body(&model, input, None, vec![]);
            eprintln!("[model {}]", model);
            siwc.stream(None, &body, None, &mut |ev| {
                if ev.str("type") == Some("response.output_text.delta") {
                    print!("{}", ev.str("delta").unwrap_or(""));
                    let _ = std::io::stdout().flush();
                }
            })?;
            println!();
            Ok(())
        })(),
        _ => {
            eprintln!("usage: siwc selftest | ask [--model M] <prompt>\n{}", cli::HELP);
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("error: {}", mh_siwc::provider::describe(&e));
        std::process::exit(1);
    }
}
