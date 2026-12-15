# Development

For using the programs, see the [README](../README.md). This page is for working on them.

## Design

- **Harnesses** reproduce the open-source parts of existing agents — the agent loop, system prompt,
  tool names / descriptions / output formats and context compaction — so requests keep the shape
  (and prompt-cache behaviour) the upstream model was tuned for. Each harness crate has an
  `UPSTREAM.md` (or `ref/` captures) saying what is reproduced, from which upstream version, and what
  differs on purpose.
- **Providers** are independent of harnesses: an endpoint, a wire protocol and an officially supported
  way to authenticate (API keys, or an official sign-in where its terms allow third-party tools).
  Requests carry our own User-Agent; no provider borrows another client's identity.
- **Headless** modes are implemented once (`mh-headless`) over the harness-agnostic
  `mh_core::session::Session` trait: `exec` (JSONL events), `stdio` (JSON-RPC 2.0) and `mcp` (MCP
  server). Protocols: [stdio-protocol.md](stdio-protocol.md).
- **Small**: every harness binary stays under 1 MiB (Linux x86_64, budgeted release build) except
  `minimal-harness-codex`, which embeds QuickJS. The core has no dependencies, TLS comes from the
  operating system, and computer use ([cua.md](cua.md)) is an optional feature outside the budget.

## Crates

| crate | role |
|---|---|
| `mh-core` | message model, `Provider` trait, `Session` trait, headless event mapping, JSON, HTTP/1.1 (`tls` feature) |
| `mh-tls` | TLS client on the OS stack: Security.framework (macOS), `dlopen` of libssl 3 / 1.1 (Linux), SChannel via secur32/crypt32 (Windows) |
| `mh-headless` | the `stdio` (JSON-RPC 2.0) and `mcp` (MCP server) modes, shared by the binaries |
| `mh-provider` | DeepSeek official API (Anthropic-compatible Messages; `chat` feature for the OpenAI-compatible route) |
| `mh-provider-gemini` | Gemini API provider (`streamGenerateContent`, AI Studio API key) |
| `mh-siwc` | ChatGPT plan provider via OpenAI's Sign in with ChatGPT (login, refresh, Responses streaming); terms in its [README](../crates/mh-siwc/README.md) |
| `mh-tools` | tool implementations shared by harnesses (files, search, shell, jobs, web, images) |
| `mh-mcp` | MCP client (stdio, Streamable HTTP) |
| `mh-cua` | computer use: Cua Driver (`cua-driver mcp`) as the host MCP server `cua-driver-mcp` (`cua` feature of the binaries, off by default); see [cua.md](cua.md) |
| `mh-quickjs` | QuickJS (Bellard, 2026-06-04, MIT) behind a narrow C shim: the JavaScript engine of the codex-like code mode |
| `mh-harness-dsh` | the dsh-like harness (prompt, tool list, loop, compaction, subagents, plan, goals, skills) |
| `mh-harness-gemini` | the gemini-cli-like harness (prompt, 7 tools, session context, compression); see its `UPSTREAM.md` |
| `mh-harness-agy` | the agy-like harness (Antigravity CLI 1.5.12's prompt, 10 tools + 3 MCP tools when servers are configured, message wrapping, checkpoint compaction, subagents); see its `UPSTREAM.md` |
| `mh-harness-codex` | the codex-like harness in code mode (openai/codex rust-v0.177.4: `additional_tools` with JavaScript `exec` / `wait` / `send_message_to_user_async`, nested unified exec, apply_patch, view_image, clock and MCP resource tools, base instructions, permissions + environment context, AGENTS.md, inline compaction, deferred `mcp__<server>` namespaces) on the Responses API; see its `UPSTREAM.md` |
| `minimal-harness-dsh` | binary: dsh-like harness + DeepSeek provider (+ ChatGPT plan, default feature `chatgpt`): `exec`, `stdio`, `mcp` |
| `minimal-harness-gemini` | binary: gemini-cli-like harness + Gemini provider: `exec` |
| `minimal-harness-agy` | binary: agy-like harness + Gemini provider (public API key): `exec`, `stdio`, `mcp` |
| `minimal-harness-codex` | binary: codex-like harness + OpenAI API key or ChatGPT plan: `exec`, `stdio`, `mcp` |

## Features

| feature | binaries | default | does |
|---|---|---|---|
| `tls` | all | on | `https://` endpoints without a forward proxy, on the OS TLS stack |
| `chatgpt` | `minimal-harness-dsh` | on | `--provider chatgpt` and `login` / `accounts` / `models` / `refresh` / `logout` (`--no-default-features --features tls` drops it); in `minimal-harness-codex` the ChatGPT plan is always built in |
| `chat` | `minimal-harness-dsh` | off | DeepSeek's OpenAI-compatible route (`--protocol chat`) |
| `cua` | all | off | computer use through Cua Driver (`--cua-driver`); outside the 1 MiB budget |

## Size budget

`scripts/size.sh` builds every binary in release for Linux x86_64 (the reference target), macOS arm64
(on a Mac) and Windows x86_64 (`x86_64-pc-windows-gnu`), prints the bytes and fails when one other
than `minimal-harness-codex` is over 1,048,576 bytes.

- Default `MH_TOOLCHAIN=nightly`: `-Zbuild-std=std,panic_abort` and `-Cpanic=immediate-abort` (no
  unwinding or panic messages; a panic aborts at once). Needs `rustup toolchain install nightly -c rust-src`.
- `MH_TOOLCHAIN=stable`: plain `cargo build --release` (over budget since the `stdio` / `mcp` modes;
  kept buildable).
- `FEATURES=chatgpt` / `FEATURES=cua`: sizes with optional features (each binary that declares them).
- Cross builds use [`cargo zigbuild`](https://github.com/rust-cross/cargo-zigbuild) (Linux from a
  Mac, Windows from anywhere). The `-msvc` Windows target cannot build QuickJS (`pthread.h`,
  `sys/time.h`), so Windows is the GNU target with zig's mingw-w64 + UCRT.
- `.cargo/config.toml` links Linux executables non-PIE (`relocation-model=static`, saves ~52 KB);
  `size.sh` replaces it through `RUSTFLAGS`, so its nightly Linux builds are PIE again (+9 KB with the
  rebuilt std). `cargo install --git` does not read the repository's `.cargo/config.toml`.

Last measured (Linux x86_64, nightly): dsh 815,288 · gemini 542,360 · agy 517,080 · codex 1,320,456 bytes.

## Checks

Tests: `cargo test --workspace`.

Mock-driven checks (no real keys; most need a checkout of agent-dongle for its mock LLM,
`DONGLE_DIR`, default `~/workspace/agent-dongle/agent`):

| script | checks |
|---|---|
| `scripts/stdio-mock.py` | the `stdio` mode against dongle-agent's mock LLM: streamed turns, attachments, interrupt, plan mode, history export and resume, goals |
| `scripts/mcp-mock.py` | the `mcp` mode: initialize, `run` with subagents, progress, `reply`, cancellation |
| `scripts/cua-demo.py` | computer use end to end on a mock LLM, with a mock or the real Cua Driver |
| `scripts/compare-dongle.sh` | dsh-like request bodies against dongle-agent on the same mock script |
| `scripts/compare-gemini.sh` | request bodies against captured gemini-cli requests on the same mock script |
| `scripts/compare-agy.sh` | request bodies against captured agy requests, intentional differences printed |
| `scripts/compare-codex.sh` | request bodies against captured `codex exec` requests in code mode on the same mock scripts: JavaScript execution, yield + wait, mid-turn compaction, MCP servers |

Mock servers you can point a binary at with `--base-url` (or the provider's base-URL variable):

| mock | speaks | usage |
|---|---|---|
| agent-dongle `tools/mock_llm.py` | DeepSeek Messages (`…/messages`) and chat completions | `mock_llm.py --port P --out DIR --script script.json`; script = `[{"text": …} \| {"tool_calls": [{"name", "arguments"}]}, …]`; then `DEEPSEEK_BASE_URL=http://127.0.0.1:P` |
| `scripts/gemini_mock.py` | Gemini `streamGenerateContent` | `gemini_mock.py PORT SCRIPT.json LOG.jsonl`; `GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:PORT` |
| `scripts/codex_mock.py` | OpenAI Responses | `codex_mock.py PORT SCRIPT.json LOG.jsonl`; `OPENAI_BASE_URL=http://127.0.0.1:PORT/v1` |
| `scripts/agy_mcp_mock.py`, `scripts/codex_mcp_mock.py` | MCP servers (stdio) | for `--mcp-config` |

Every request body can also be logged with `--dump-requests FILE`.
