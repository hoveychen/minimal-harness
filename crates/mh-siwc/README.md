# mh-siwc — Codex / ChatGPT subscription provider

Runs minimal-harness on a ChatGPT / Codex subscription using the Codex OAuth flow backed by
`crates/mh-auth` (`Provider::Codex`).

## Registration & storage

- Uses the public Codex OAuth client (`client_id=app_EMoamEEZ73f0CkXaXp7hrann`) with PKCE (S256)
  against `https://auth.openai.com/oauth/authorize` and `https://auth.openai.com/oauth/token`
  (`redirect_uri=http://localhost:1455/auth/callback`).
- `login` starts a local loopback listener on `127.0.0.1:1455` and falls back to pasting the
  callback URL (or `--manual` for headless/remote environments).
- Account identity (`chatgpt_account_id`, `chatgpt_plan_type`, `email`) is extracted from the
  returned JWTs.
- Tokens are stored locally via `mh-auth` under `~/.config/minimal-harness/codex/` (files `0600`,
  directory `0700`; override with `MH_AUTH_CODEX_HOME` or `MH_AUTH_HOME`).
- Refresh is serialized across processes via `accounts/<id>.lock` whenever fewer than 5 minutes
  remain; HTTP 401 or a response containing `refresh_token_` marks the account `needs_reauth`.

## Upstream protocol

- Default base URL: `https://chatgpt.com/backend-api/codex` (override with `--base-url` or
  `MH_CODEX_BASE_URL`).
- Streaming Responses: `POST {base_url}/responses` (`store: false`, `stream: true`).
- Model list: `GET {base_url}/models`.
- Headers: `Authorization: Bearer <access_token>`, `ChatGPT-Account-Id: <account_id>` (when
  present), `User-Agent` (overridable via `--user-agent` / `MH_USER_AGENT`).

## As a minimal-harness provider

`provider::ChatGpt` implements `mh_core::Provider`, so `minimal-harness-codex` and
`minimal-harness-dsh` (`--features chatgpt`) can run directly on a saved Codex subscription
account. Transient failures (network errors, interrupted streams, HTTP 5xx, 429) are retried with
backoff and emitted as `retry` events; expired or revoked credentials prompt for `login`.

## Using it

With `minimal-harness-codex` (enabled by default):

```sh
minimal-harness-codex login                     # opens browser; --no-browser / --manual supported
minimal-harness-codex accounts                  # saved accounts, * = active
minimal-harness-codex models                    # account's model list
minimal-harness-codex exec --provider codex [--model SLUG] [--account ID|EMAIL] "prompt"
minimal-harness-codex refresh | logout
```

With `minimal-harness-dsh` (build with `--features chatgpt`):

```sh
cargo build --release -p minimal-harness-dsh --features chatgpt
minimal-harness-dsh login
minimal-harness-dsh exec --provider chatgpt [--model SLUG] [--account ID|EMAIL] "prompt"
```

`--provider` accepts `codex` or `chatgpt` (env `MH_PROVIDER`); `--account` reads
`MH_CODEX_ACCOUNT` or `MH_CHATGPT_ACCOUNT` and matches by id, email, or `chatgpt_account_id`.
