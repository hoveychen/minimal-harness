//! Manual driver for mh-siwc, on mh-core's HTTP/TLS client (env MH_LLM_PROXY for a forward proxy).
//!
//!   cargo run -p mh-siwc --example siwc -- login [--new] [--account <client_id>] [--reconsent]
//!   cargo run -p mh-siwc --example siwc -- accounts | models | refresh | logout
//!   cargo run -p mh-siwc --example siwc -- selftest
//!   cargo run -p mh-siwc --example siwc -- ask [--model <slug>] <prompt…>
//!
//! The binaries offer the same account subcommands (`minimal-harness-dsh login`, …).

use mh_siwc::json::Json;
use mh_siwc::net::CoreTransport;
use mh_siwc::{cli, responses};
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let proxy = std::env::var("MH_LLM_PROXY").ok().filter(|v| !v.is_empty());
    let res: mh_siwc::Result<()> = match args.first().map(|s| s.as_str()) {
        Some(c) if cli::COMMANDS.contains(&c) => std::process::exit(cli::run(&args, proxy)),
        Some("selftest") => (|| {
            let t = CoreTransport { proxy: proxy.clone(), ..Default::default() };
            let d = mh_siwc::oauth::discover(&t)?;
            let keys = mh_siwc::oauth::fetch_jwks(&t, &d)?;
            println!("discovery ok: jwks_uri={} revocation={:?}", d.jwks_uri, d.revocation_endpoint);
            println!("JWKS ok: {} RS256 key(s), modulus bits {:?}", keys.len(), keys.iter().map(|k| k.n.len() * 8).collect::<Vec<_>>());
            let siwc = cli::open(proxy.clone()).map_err(|e| mh_siwc::Error::new("config", e))?;
            println!("storage dir: {} (host id {})", siwc.store.dir.display(), siwc.store.host_id()?);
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
                None => siwc.models(None)?.first().map(|m| m.slug.clone()).ok_or_else(|| mh_siwc::Error::new("no_models", "model list is empty"))?,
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
