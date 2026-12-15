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

The HTTP transport is injected (`transport::Transport`); the crate itself has no dependencies.

## Trying it

`examples/siwc.rs` is a temporary driver that uses the system `curl` for HTTPS:

```
cargo run -p mh-siwc --example siwc -- selftest      # public discovery + JWKS only
cargo run -p mh-siwc --example siwc -- login         # opens the browser
cargo run -p mh-siwc --example siwc -- models
cargo run -p mh-siwc --example siwc -- ask "Say exactly: Hello, world!"
cargo run -p mh-siwc --example siwc -- logout
```
