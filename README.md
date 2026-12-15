# minimal-harness

Small, headless coding-agent harnesses in Rust.

- **Harnesses** reproduce the open-source parts of existing agents — the agent loop, system prompt,
  tool names / descriptions / output formats and context compaction — so requests keep the shape
  (and prompt-cache behaviour) the upstream model was tuned for: `dsh`-like (DeepSeek Harness) first,
  then `codex`-like, `opencode`-like, …
- **Providers** are independent of harnesses: an endpoint, a wire protocol and an officially supported
  way to authenticate (API keys, or an official CLI's login where its terms allow third-party use).
- **Headless**: `exec` (one shot, JSONL events on stdout), `stdio` (long-lived JSON-RPC 2.0 session over
  stdin/stdout) and `mcp` (an MCP server, so another agent can use a harness as its subagent).
- **Small**: every harness binary stays under 1 MB (Linux x86_64 release); the core has no
  dependencies, TLS comes from the operating system, and computer use (Cua Driver over MCP) is an
  optional feature outside that budget.

Status: early work in progress.

## Layout

| crate | role |
|---|---|
| `mh-core` | message model, `Provider` trait, headless event mapping, JSON, HTTP/1.1 (`tls` feature) |
| `mh-tls` | TLS client on the OS stack: Security.framework (macOS), `dlopen` libssl (Linux) |
| `mh-provider` | providers; P1: DeepSeek official (Messages; `chat` feature for the OpenAI-compatible route) |
| `mh-tools` | tool implementations shared by harnesses (files, search, shell, jobs, web, images) |
| `mh-mcp` | MCP client (stdio, Streamable HTTP) |
| `mh-cua` | computer use: Cua Driver (`cua-driver mcp`) as the host MCP server `cua-driver-mcp` (`cua` feature of the binaries, off by default); see [docs/cua.md](docs/cua.md) |
| `mh-siwc` | ChatGPT plan provider via OpenAI's Sign in with ChatGPT (`chatgpt` feature, on by default in `minimal-harness-dsh`) |
| `mh-harness-dsh` | the dsh-like harness (prompt, tool list, loop, compaction, subagents, plan, goals, skills) |
| `minimal-harness-dsh` | binary: dsh-like harness + DeepSeek provider, headless |
| `mh-provider-gemini` | Gemini API provider (`streamGenerateContent`, AI Studio API key) |
| `mh-harness-gemini` | the gemini-cli-like harness (prompt, 7 tools, session context, compression); see its `UPSTREAM.md` |
| `minimal-harness-gemini` | binary: gemini-cli-like harness + Gemini provider, headless |
| `mh-harness-agy` | the agy-like harness (Antigravity CLI 1.5.12's prompt, 13 tools, message wrapping, checkpoint compaction, subagents); see its `UPSTREAM.md` |
| `minimal-harness-agy` | binary: agy-like harness + Gemini provider (public API key), headless: `exec`, `stdio`, `mcp` |
| `mh-quickjs` | QuickJS (Bellard, 2026-06-04, MIT) behind a narrow C shim: the JavaScript engine of the codex-like code mode |
| `mh-harness-codex` | the codex-like harness in code mode (openai/codex rust-v0.177.4, default model gpt-6.3-astra: `additional_tools` with JavaScript `exec` / `wait` / `send_message_to_user_async`, nested unified exec, apply_patch, view_image, clock and MCP resource tools, base instructions, permissions + environment context, AGENTS.md, inline compaction) on the Responses API; see its `UPSTREAM.md` |
| `minimal-harness-codex` | binary: codex-like harness + OpenAI API key or ChatGPT plan (`mh-siwc`), headless: `exec`, `stdio`, `mcp` |

## Usage

```sh
DEEPSEEK_API_KEY=sk-... minimal-harness-dsh exec --workdir . "Fix the failing test"
```

stdout is JSONL, one event per line (`session.started`, `turn.started`, `item.delta` / `item.started` /
`item.completed`, `usage`, `retry`, `notice`, `compaction`, `offload`, `goal_round`, `system_update`,
`subagent.started`, `error`, `turn.completed` / `turn.failed`); see `crates/mh-core/src/event.rs`.
Chain prompts in one session with ` ;; `. `minimal-harness-dsh help` lists the flags.

Long-lived modes ([docs/stdio-protocol.md](docs/stdio-protocol.md)):

- `minimal-harness-dsh stdio [flags]`: JSON-RPC 2.0 on stdin/stdout — sessions, turns with attachments,
  interrupt, plan mode and plan review, goals, subagent control, history export and resume; events are
  the `exec` objects as `event` notifications. What a UI such as dongle-agent drives as a child process.
- `minimal-harness-dsh mcp [flags]`: an MCP server with the tools `run` (new session, returns once the
  task and its subagents have settled) and `reply` (continue it), with progress notifications and
  cancellation. Add it to another agent's MCP config to use the harness as a subagent.

ChatGPT plan (default feature `chatgpt`; `--no-default-features --features tls` drops it): `minimal-harness-dsh login`, then `exec --provider chatgpt …`;
terms, limits and the request mapping are in [crates/mh-siwc/README.md](crates/mh-siwc/README.md).

```sh
GEMINI_API_KEY=... minimal-harness-gemini exec --model gemini-4-neon --workdir . "Fix the failing test"
```

Same event stream. Authentication is a Google AI Studio API key; Vertex AI and subscription OAuth are
interface slots only. Google AI Ultra subscribers can claim the monthly Gemini API credit in AI Studio
and use it through an API key.

```sh
GEMINI_API_KEY=... minimal-harness-agy exec --workdir . "Fix the failing test ;; /compact"
```

The agy-like harness speaks to the public Gemini API only (no Cloud Code, no agy sign-in); in `stdio`
its `ask_question` tool asks through the `question` event and `question/answer`.

```sh
OPENAI_API_KEY=sk-... minimal-harness-codex exec --workdir . "Fix the failing test"
minimal-harness-codex login && minimal-harness-codex exec --provider chatgpt --workdir . "Fix the failing test"
```

The codex-like harness reads AGENTS.md from `$CODEX_HOME` (default `~/.codex`) and the project, as
codex does, and nothing else there; it identifies itself as `minimal-harness-codex`, not as codex.

It also takes MCP servers (`--mcp-config FILE|URL`, env `MH_MCP_CONFIG`, `{"mcpServers": …}` as the
other binaries; none by default), shown to the model as codex code mode does: deferred
`mcp__<server>` namespaces in a `<tools>` list, the tools called from JavaScript through
`tools.mcp__<server>__<tool>` with TypeScript declarations in `ALL_TOOLS`.

Computer use (optional, outside the 1 MiB budget): build with `--features cua` (dsh, gemini, agy,
codex) and the harness finds an installed [Cua Driver](https://github.com/trycua/cua)
(`--cua-driver auto|off|PATH`, env `MH_CUA_DRIVER`) and gives the model its tools, each harness in
its upstream's MCP form. Details, permissions and the mock: [docs/cua.md](docs/cua.md).

```sh
cargo build --release -p minimal-harness-dsh --features cua
DEEPSEEK_API_KEY=sk-... minimal-harness-dsh exec --cua-driver auto "Open Calculator and compute 12*34"
```

Checks: `scripts/size.sh` (1 MiB budget per binary except `minimal-harness-codex`, which embeds QuickJS, built with nightly `-Zbuild-std` and
`panic=immediate-abort`; `MH_TOOLCHAIN=stable` for the plain build; `FEATURES=chatgpt` for the optional provider, `FEATURES=cua` for computer use),
`scripts/cua-demo.py` (computer use end to end on a mock LLM, mock or real Cua Driver),
`scripts/stdio-mock.py` / `scripts/mcp-mock.py` (the `stdio` and `mcp` modes against dongle-agent's mock LLM),
`scripts/compare-dongle.sh` (request bodies against dongle-agent on the same mock script),
`scripts/compare-gemini.sh` (request bodies against captured gemini-cli requests on the same mock
script), `scripts/compare-agy.sh` (request bodies against captured agy requests, intentional
differences printed), `scripts/compare-codex.sh` (request bodies against captured `codex exec`
requests in code mode on the same mock scripts: JavaScript execution, yield + wait, mid-turn compaction,
MCP servers).

## License

Dual-licensed under MIT or Apache-2.0, at your option. See `NOTICE` for the upstream projects whose
prompts and tool semantics are reproduced.
