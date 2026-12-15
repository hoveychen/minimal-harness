//! Manual end-to-end driver for mh-siwc until it is wired into the minimal-harness binary.
//!
//!   cargo run -p mh-siwc --example siwc -- login [--new] [--account <client_id>] [--reconsent]
//!   cargo run -p mh-siwc --example siwc -- accounts | models | refresh | logout
//!   cargo run -p mh-siwc --example siwc -- ask [--model <slug>] <prompt…>
//!
//! TEMPORARY transport: shells out to the system `curl` (headers/tokens/body are passed through a
//! curl config on stdin, never argv). It will be replaced by mh-core's HTTP/TLS client.

use mh_siwc::json::Json;
use mh_siwc::transport::{Request, Response, Transport};
use mh_siwc::{responses, LoginOpts, Siwc, Store};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

struct Curl;

fn cfg_quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

struct CurlBody {
    r: BufReader<ChildStdout>,
    child: Child,
}
impl Read for CurlBody {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.r.read(b)
    }
}
impl Drop for CurlBody {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Transport for Curl {
    fn send(&self, req: Request) -> Result<Response, String> {
        let mut cfg = format!(
            "silent\nshow-error\nhttp1.1\nno-buffer\nproto = \"=https\"\nmax-time = 600\nconnect-timeout = 20\ndump-header = \"-\"\nrequest = {}\nurl = {}\n",
            cfg_quote(req.method),
            cfg_quote(&req.url)
        );
        for (k, v) in &req.headers {
            cfg.push_str(&format!("header = {}\n", cfg_quote(&format!("{}: {}", k, v))));
        }
        if !req.body.is_empty() {
            let b = String::from_utf8(req.body).map_err(|e| e.to_string())?;
            if b.starts_with('@') {
                return Err("body must not start with @".into());
            }
            cfg.push_str(&format!("data-binary = {}\n", cfg_quote(&b)));
        }
        let mut child = Command::new("curl")
            .args(["-K", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run curl: {}", e))?;
        child.stdin.take().unwrap().write_all(cfg.as_bytes()).map_err(|e| e.to_string())?;
        let mut r = BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut status_line = String::new();
            if r.read_line(&mut status_line).map_err(|e| e.to_string())? == 0 {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                let _ = child.wait();
                return Err(format!("curl: {}", err.trim()));
            }
            let status: u16 = status_line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or("bad status line")?;
            let mut headers = Vec::new();
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).map_err(|e| e.to_string())? == 0 || l.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = l.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            // skip 1xx and proxy CONNECT responses
            if status < 200 || status_line.to_ascii_lowercase().contains("connection established") {
                continue;
            }
            return Ok(Response { status, headers, body: Box::new(CurlBody { r, child }) });
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = Store::default_dir().expect("cannot determine config dir (set MH_SIWC_HOME)");
    let siwc = Siwc::new(Box::new(Curl), Store::new(dir.clone()));
    let flag = |f: &str| args.iter().any(|a| a == f);
    let opt = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    let res: mh_siwc::Result<()> = match args.first().map(|s| s.as_str()) {
        Some("login") => {
            let acct = opt("--account");
            siwc.login(LoginOpts {
                new_account: flag("--new"),
                client_id: acct.as_deref(),
                reconsent: flag("--reconsent"),
                timeout: Duration::from_secs(600),
                open: &mut |url| mh_siwc::oauth::open_browser(url),
                notice: &mut |m| eprintln!("{}", m),
            })
            .map(|p| {
                println!("signed in: {}", p.label());
                println!("  client_id: {}", p.client_id);
                println!("  scopes: {}", p.scopes.join(" "));
                println!("  ChatGPT plan usage: {}", if p.sharing() { "enabled" } else { "NOT granted (run login --reconsent)" });
                println!("  stored in: {}", dir.join("accounts").join(format!("{}.json", p.client_id)).display());
            })
        }
        Some("selftest") => (|| {
            let d = mh_siwc::oauth::discover(&Curl)?;
            let keys = mh_siwc::oauth::fetch_jwks(&Curl, &d)?;
            println!("discovery ok: jwks_uri={} revocation={:?}", d.jwks_uri, d.revocation_endpoint);
            println!("JWKS ok: {} RS256 key(s), modulus bits {:?}", keys.len(), keys.iter().map(|k| k.n.len() * 8).collect::<Vec<_>>());
            println!("storage dir: {} (host id {})", dir.display(), siwc.store.host_id()?);
            Ok(())
        })(),
        Some("accounts") => siwc.store.list().map(|ps| {
            let active = siwc.store.active();
            for p in ps {
                let mark = if active.as_deref() == Some(&p.client_id) { "*" } else { " " };
                println!("{} {}  {}  {}  plan={}", mark, p.client_id, p.email.as_deref().unwrap_or("-"), p.status, p.sharing());
            }
        }),
        Some("models") => siwc.models(None).map(|ms| {
            for m in ms {
                println!("{}\t{}", m.slug, m.display_name);
            }
        }),
        Some("refresh") => siwc.refresh_now(None).map(|p| println!("refreshed; access token valid until {}", mh_siwc::store::rfc3339(p.expires_at()))),
        Some("logout") => siwc.logout(None).map(|ok| {
            if ok {
                println!("signed out; refresh token revoked")
            } else {
                println!("signed out locally; remote revocation NOT confirmed — you can disconnect the app in ChatGPT Settings")
            }
        }),
        Some("ask") => (|| {
            let model = match opt("--model") {
                Some(m) => m,
                None => siwc.models(None)?.first().map(|m| m.slug.clone()).ok_or_else(|| mh_siwc::Error::new("no_models", "model list is empty"))?,
            };
            let mut skip = false;
            let prompt: Vec<&str> = args[1..]
                .iter()
                .filter(|a| {
                    if skip {
                        skip = false;
                        return false;
                    }
                    if *a == "--model" {
                        skip = true;
                        return false;
                    }
                    true
                })
                .map(|s| s.as_str())
                .collect();
            let input = Json::Arr(vec![Json::obj().with("role", "user").with("content", prompt.join(" "))]);
            let body = responses::request_body(&model, input, None, vec![]);
            eprintln!("[model {}]", model);
            siwc.stream(None, &body, &mut |ev| {
                if ev.str("type") == Some("response.output_text.delta") {
                    print!("{}", ev.str("delta").unwrap_or(""));
                    let _ = std::io::stdout().flush();
                }
            })?;
            println!();
            Ok(())
        })(),
        _ => {
            eprintln!("usage: siwc login [--new] [--account <client_id>] [--reconsent] | accounts | models | ask [--model M] <prompt> | refresh | logout");
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("error: {}", e);
        if e.code == "subscription_sharing_usage_limit_exceeded" {
            eprintln!("See ChatGPT Settings → Usage: https://chatgpt.com/settings/usage");
        }
        std::process::exit(1);
    }
}
