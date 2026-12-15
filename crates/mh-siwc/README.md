# mh-siwc — ChatGPT plan provider via "Sign in with ChatGPT"

Lets a user run minimal-harness on **their own** ChatGPT plan, using OpenAI's official
[Sign in with ChatGPT](https://developers.openai.com/siwc) flow for open-source tools
("ChatGPT plan usage"). Implemented from OpenAI's public documentation; no OpenAI code is included.

## Terms and limits

Use is governed by the [Sign in with ChatGPT terms](https://openai.com/policies/sign-in-with-chatgpt-terms/).
In particular:

- **Our own identity.** On first sign-in minimal-harness registers itself through dynamic
  registration (`client_id=dynamic_agent_client`, `agent_name_hint=minimal-harness`, plus a random
  per-host `ext_agent_host_id`), then uses the client id OpenAI issues for that account. It never
  uses another application's client id and never presents itself as another application.
- **Local, per-user credentials.** Tokens are stored only on the user's machine
  (`~/.config/minimal-harness/chatgpt/`, files `0600`, directory `0700`; override with
  `MH_SIWC_HOME`). They are never logged, uploaded or shared.
- **No resale, no sharing.** Do not charge for access through this provider and do not let other
  people use your signed-in session (for example by exposing it as a shared service).
- **Subagent / MCP use** of this provider is allowed for the signed-in user's own work, under the
  same terms.
- Usage counts against the user's plan limits; see [ChatGPT Settings → Usage](https://chatgpt.com/settings/usage).
  Users can disconnect the app there at any time.

## What is implemented

| Doc step | Implementation |
|---|---|
| Host id (`urn:uuid:…`, persisted) | `store::Store::host_id` |
| Authorization request (PKCE S256, state, nonce, scopes, `resource`) | `oauth::authorize_url` |
| Loopback callback on `127.0.0.1` (port 1455, else any free port), `/auth/callback` | `oauth::CallbackServer` |
| Callback checks (state, `access_denied`, issued `client_id`, mismatch) | `oauth::check_callback` |
| Issued client id saved before code exchange | `Siwc::login` |
| Code exchange / refresh / revocation (form POST, no secret) | `oauth::exchange_code`, `oauth::refresh`, `oauth::revoke` |
| ID token: RS256 signature against the published JWKS, `iss`, `aud`, `azp`, `exp`, `iat`, `nonce`, `sub` | `jwt::verify_id_token` (dependency-free RSA/SHA-256 in `crypto`) |
| Same-account check on re-authorization and refresh | `Siwc::login`, `Siwc::refresh_locked` |
| Plan permission (`chatgpt.tokens.use.direct` granted) | `Profile::sharing` |
| One record per issued client id; atomic 0600 writes; serialized refresh (lock file) | `store` |
| Model list (`visibility == "list"`, server order) | `responses::list_models` |
| Responses streaming (`store:false`, `stream:true`, success only on `response.completed`) | `responses::stream_response` |
| Structured / admission errors, terminal vs. transient refresh errors | `responses::api_error`, `Error::is_terminal_refresh` |

HTTP goes through the injected `transport::Transport`; binaries use `net::CoreTransport`
(mh-core's HTTP/1.1 client on the OS TLS stack, or a forward proxy via `MH_LLM_PROXY`).

## As a minimal-harness provider

`provider::ChatGpt` implements mh-core's `Provider`, so any harness can run on it. The request is
shaped by the [preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)
of ChatGPT plan usage:

| harness request | Responses request | doc |
|---|---|---|
| system prompt | `instructions` | "Use instructions or developer messages; explicit `{type:"message", role:"system"}` items are rejected" |
| system prompt update recorded in history | `{"type":"message","role":"developer"}` item | same |
| tools (any harness: dsh's 24, MCP tools, …) | one tool `{"type":"namespace","name":"harness","tools":[{"type":"function",…,"strict":false}…]}` | "Group function/custom tools in namespaces or supply them through `additional_tools` input items"; namespace format: [function calling → Defining namespaces](https://developers.openai.com/api/docs/guides/function-calling) |
| tool calls | `function_call` items come back with `namespace:"harness"`; replayed in `input` with `call_id`, `name`, `namespace`, `arguments` | Responses API reference, `function_call.namespace` |
| tool results | `function_call_output` (`output` text, or `input_text`/`input_image` parts when a result has images) | Responses API reference |
| history | the whole history in `input` on every request; `previous_response_id` is never sent; `store:false`, `stream:true` | "Conversation state: Omit `previous_response_id` over HTTP"; "Set `store: false` and `stream: true`" |
| reasoning effort `off` / `low` / `high` / `max` | `reasoning` omitted / `low` / `high` / `xhigh`, with `summary:"auto"` | our mapping |
| reasoning items | requested with `include:["reasoning.encrypted_content"]` and replayed (id + `encrypted_content` + summary), as stateless use requires | Responses API reference, `include` / reasoning item |
| `max_tokens` | not sent (`max_output_tokens` is unsupported) | "Unsupported fields" |
| `temperature`, `top_p`, `metadata`, `user`, `truncation`, `background`, … | dropped by `responses::request_body` | "Unsupported fields" |
| auxiliary requests (titles) | no tools | — |
| server-side web search | not offered (`web_search` tool reports it unavailable) | "Web search remains subject to model and account/workspace policy" |

Not usable on this route and never sent: image generation, file search, Code Interpreter, computer
use, hosted MCP/connectors, `tool_search`. Local MCP servers of the harness are ordinary function
tools inside the namespace and work.

Errors: transient failures (network, `stream_interrupted`, HTTP 5xx, 429 other than a usage limit,
`subscription_sharing_usage_unavailable`, `subscription_sharing_user_unavailable`) are retried up
to 5 times with backoff (reported as `retry` events); a usage limit
(`subscription_sharing_usage_limit_exceeded`) fails the turn with a pointer to ChatGPT Settings →
Usage; an expired connection asks for `login`. Tokens are refreshed (serialized across processes)
when less than 5 minutes remain; `earliest_refresh_at` is saved as returned and not enforced.

## Using it

Build a binary with the `chatgpt` feature (off by default; see `scripts/size.sh` with
`FEATURES=chatgpt` for its size):

```
cargo build --release -p minimal-harness-dsh --features chatgpt
minimal-harness-dsh login                 # opens the browser; --no-browser prints the URL
minimal-harness-dsh accounts              # saved accounts, * = active
minimal-harness-dsh models                # the account's model list
minimal-harness-dsh exec --provider chatgpt [--model SLUG] [--account CLIENT_ID] "prompt"
minimal-harness-dsh refresh | logout
```

`--provider` / `--account` also read `MH_PROVIDER` / `MH_CHATGPT_ACCOUNT`; without `--model` the
first model of the account's list is used. The same subcommands are in `mh_siwc::cli` for other
binaries. `examples/siwc.rs` is a development driver with the same subcommands plus `selftest`
(public discovery + JWKS) and `ask` (one plain request).
