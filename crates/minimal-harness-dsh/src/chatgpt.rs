//! The ChatGPT / Codex subscription provider in this binary (`chatgpt` feature):
//! `--provider chatgpt` (or `codex`), `--account`, and the account/model subcommands from
//! `mh_siwc::cli`. Without the feature none of this is compiled, so the DeepSeek-only binary is
//! unchanged.

use mh_core::provider::Provider;
use std::sync::Arc;

pub const HELP: &str = "Provider:
  --provider P          deepseek (default) | chatgpt | codex     env MH_PROVIDER
ChatGPT / Codex subscription provider (OAuth via mh-auth):
  --account ID          saved account (id, email, or account_id) env MH_CHATGPT_ACCOUNT / MH_CODEX_ACCOUNT
  --model M             default: first model of the account's list
  --llm-proxy and --dump-requests apply; --base-url/--api-key/--protocol do not";

/// Environment variables for [`Sel::take`] (read before the command line, like the others).
pub const ENV: [(&str, &str); 3] = [
    ("MH_PROVIDER", "provider"),
    ("MH_CHATGPT_ACCOUNT", "account"),
    ("MH_CODEX_ACCOUNT", "account"),
];

#[derive(Default)]
pub struct Sel {
    pub chatgpt: bool,
    pub account: Option<String>,
}

impl Sel {
    /// Take a provider option; false if `k` is not one.
    pub fn take(&mut self, k: &str, v: &str) -> Result<bool, String> {
        match k {
            "provider" => {
                self.chatgpt = match v {
                    "deepseek" => false,
                    "chatgpt" | "codex" => true,
                    _ => return Err(format!("unknown provider {} (deepseek | chatgpt | codex)", v)),
                }
            }
            "account" => self.account = Some(v.to_string()).filter(|s| !s.is_empty()),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Run an account subcommand if `args[0]` is one; returns its exit status.
pub fn subcommand(args: &[String]) -> Option<i32> {
    let c = args.first()?;
    if !mh_siwc::cli::COMMANDS.contains(&c.as_str()) {
        return None;
    }
    let proxy = std::env::var("MH_LLM_PROXY").ok().filter(|v| !v.is_empty() && v != "none");
    Some(mh_siwc::cli::run(args, proxy))
}

/// The ChatGPT / Codex provider when selected (`model` empty: the account's first listed model).
pub fn build(
    sel: &Sel,
    model: &str,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
) -> Option<Result<Arc<dyn Provider>, String>> {
    if !sel.chatgpt {
        return None;
    }
    Some((|| {
        let siwc = mh_siwc::cli::open_with(llm_proxy, user_agent)?;
        let model = if model.is_empty() {
            mh_siwc::provider::default_model(&siwc, sel.account.as_deref())?
        } else {
            model.to_string()
        };
        let p: Arc<dyn Provider> = Arc::new(mh_siwc::provider::ChatGpt {
            siwc,
            model,
            account: sel.account.clone(),
            dump,
        });
        Ok(p)
    })())
}
