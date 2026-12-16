//! The ChatGPT / Codex subscription provider in this binary (`chatgpt` feature):
//! `--provider chatgpt` (or `codex`), `--account`, and the account/model subcommands from
//! `mh_siwc::cli`. Without the feature none of this is compiled, so the binary stays lean.

use mh_core::provider::Provider;
use std::sync::Arc;

pub const HELP: &str = "ChatGPT / Codex subscription provider (--provider chatgpt|codex, OAuth via mh-auth):
  --account ID          saved account (id, email, or account_id) env MH_CHATGPT_ACCOUNT / MH_CODEX_ACCOUNT
  --model M             default: first model of the account's list
  --llm-proxy and --dump-requests apply; --base-url/--api-key/--protocol do not";

/// Run an account subcommand if `args[0]` is one; returns its exit status.
pub fn subcommand(args: &[String]) -> Option<i32> {
    let c = args.first()?;
    if !mh_siwc::cli::COMMANDS.contains(&c.as_str()) {
        return None;
    }
    let proxy = std::env::var("MH_LLM_PROXY").ok().filter(|v| !v.is_empty() && v != "none");
    Some(mh_siwc::cli::run(args, proxy))
}

/// The ChatGPT / Codex provider (`model` empty: the account's first listed model).
pub fn build(
    account: Option<String>,
    model: &str,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
) -> Result<Arc<dyn Provider>, String> {
    let siwc = mh_siwc::cli::open_with(llm_proxy, user_agent)?;
    let model = if model.is_empty() {
        mh_siwc::provider::default_model(&siwc, account.as_deref())?
    } else {
        model.to_string()
    };
    let p: Arc<dyn Provider> = Arc::new(mh_siwc::provider::ChatGpt {
        siwc,
        model,
        account,
        dump,
    });
    Ok(p)
}
