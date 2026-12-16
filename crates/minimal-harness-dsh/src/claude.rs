//! Claude Messages provider integration for `minimal-harness-dsh`:
//! `--provider claude` (API key via `--api-key`/`ANTHROPIC_API_KEY` or subscription OAuth via
//! `mh-auth`), `--account` (`MH_CLAUDE_ACCOUNT`), and `claude login|accounts|refresh|logout`
//! subcommands.

use mh_core::provider::Provider;
use mh_provider::claude::{Auth, Client};
use std::sync::Arc;

pub const HELP: &str = "Claude provider (--provider claude, Anthropic Messages API):
  --base-url URL        default https://api.anthropic.com           env ANTHROPIC_BASE_URL
  --api-key KEY         optional; uses OAuth subscription if unset  env ANTHROPIC_API_KEY
  --model M             default claude-sonnet-4-6                   env MH_MODEL
  --account ID          saved Claude account (id, email, uuid)      env MH_CLAUDE_ACCOUNT
  claude login|accounts|refresh|logout   manage Claude subscription OAuth credentials";

/// Extract the Claude auth subcommand arguments if `args` targets Claude account management.
///
/// Routing rules:
/// - `claude <subcmd> ...` (or bare `claude`): always routed to Claude auth CLI.
/// - `--provider claude <subcmd> ...` / `<subcmd> --provider claude ...` /
///   `MH_PROVIDER=claude <subcmd> ...` where `<subcmd>` is in `mh_auth::cli::COMMANDS`:
///   routed to Claude auth CLI (with `--provider claude` stripped).
/// - Without the `chatgpt` feature, bare `login|accounts|refresh|logout` routes to Claude.
/// - With the `chatgpt` feature and no explicit Claude selector, returns `None` so
///   `chatgpt::subcommand` preserves existing ChatGPT/Codex routing.
pub(crate) fn extract_subcommand(args: &[String], env_provider: Option<&str>) -> Option<Vec<String>> {
    let first = args.first()?.as_str();
    if first == "claude" {
        return Some(args[1..].to_vec());
    }

    let mut explicit_provider: Option<String> = None;
    let mut cleaned: Vec<String> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--provider" {
            if let Some(v) = args.get(i + 1) {
                explicit_provider = Some(v.clone());
                i += 2;
                continue;
            }
        } else if let Some(v) = a.strip_prefix("--provider=") {
            explicit_provider = Some(v.to_string());
            i += 1;
            continue;
        }
        cleaned.push(a.clone());
        i += 1;
    }

    let cmd = cleaned.first().map(String::as_str)?;
    if !mh_auth::cli::COMMANDS.contains(&cmd) {
        return None;
    }

    let effective_provider = explicit_provider.as_deref().or(env_provider);
    if effective_provider == Some("claude") {
        return Some(cleaned);
    }

    #[cfg(not(feature = "chatgpt"))]
    if effective_provider.is_none() {
        return Some(cleaned);
    }

    None
}

/// Run a Claude auth subcommand if `args` selects one; returns its exit status.
pub fn subcommand(args: &[String]) -> Option<i32> {
    let env_provider = std::env::var("MH_PROVIDER").ok();
    let sub_args = extract_subcommand(args, env_provider.as_deref())?;
    if sub_args.is_empty()
        || matches!(sub_args[0].as_str(), "help" | "--help" | "-h")
    {
        println!("{}", mh_auth::cli::help(mh_auth::Provider::Claude));
        return Some(0);
    }
    let proxy = std::env::var("MH_LLM_PROXY")
        .ok()
        .filter(|v| !v.is_empty() && v != "none");
    Some(mh_auth::cli::run(mh_auth::Provider::Claude, &sub_args, proxy))
}

/// Build a Claude [`Provider`]: uses `Auth::ApiKey` when `api_key` is non-empty,
/// otherwise `Auth::SubscriptionOAuth` backed by `mh-auth`.
pub fn build(
    base_url: &str,
    api_key: &str,
    model: &str,
    account: Option<String>,
    llm_proxy: Option<String>,
    user_agent: Option<String>,
    dump: Option<String>,
) -> Result<Arc<dyn Provider>, String> {
    let auth = if !api_key.is_empty() {
        Auth::ApiKey(api_key.to_string())
    } else {
        Auth::subscription(account)
    };
    let mut client = Client::new(base_url, auth, model);
    client.proxy = llm_proxy;
    if let Some(ua) = user_agent {
        client.user_agent = ua;
    }
    client.dump = dump;
    Ok(Arc::new(client))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn explicit_claude_prefix_always_routes_to_claude() {
        assert_eq!(extract_subcommand(&s(&["claude", "login", "--no-browser"]), None), Some(s(&["login", "--no-browser"])));
        assert_eq!(extract_subcommand(&s(&["claude", "accounts"]), Some("chatgpt")), Some(s(&["accounts"])));
        assert_eq!(extract_subcommand(&s(&["claude"]), None), Some(Vec::new()));
    }

    #[test]
    fn provider_flag_or_env_routes_auth_subcommands_to_claude() {
        assert_eq!(
            extract_subcommand(&s(&["--provider", "claude", "refresh", "--account", "a1"]), None),
            Some(s(&["refresh", "--account", "a1"]))
        );
        assert_eq!(
            extract_subcommand(&s(&["logout", "--provider=claude", "--account", "a1"]), None),
            Some(s(&["logout", "--account", "a1"]))
        );
        assert_eq!(
            extract_subcommand(&s(&["accounts"]), Some("claude")),
            Some(s(&["accounts"]))
        );
        // Non-auth commands like `exec` must not be intercepted.
        assert_eq!(extract_subcommand(&s(&["exec", "--provider", "claude", "hi"]), None), None);
    }

    #[test]
    fn bare_login_respects_chatgpt_feature_default() {
        let res = extract_subcommand(&s(&["login"]), None);
        #[cfg(feature = "chatgpt")]
        assert_eq!(res, None, "with chatgpt feature, bare login stays with chatgpt");
        #[cfg(not(feature = "chatgpt"))]
        assert_eq!(res, Some(s(&["login"])), "without chatgpt feature, bare login routes to claude");
    }
}
