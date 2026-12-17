# minimal-harness

Small, headless coding agents in Rust. Each program reproduces the open-source parts of an existing
coding agent — its agent loop, system prompt, tool names, descriptions and output formats, and
context compaction — so the requests keep the shape (and prompt-cache behaviour) the upstream model
was tuned for. There is no TUI: you drive a program from the command line, from another agent (as
its subagent over MCP), or from your own app (JSON-RPC over stdin/stdout).

Every program is a single self-contained executable under 1 MB (Linux x86_64 release build;
`minimal-harness-codex` is the exception, it embeds a JavaScript engine). TLS comes from the
operating system; nothing else needs to be installed next to it.

Status: four harnesses work end to end (`exec`, and `stdio` / `mcp` where listed below) and are
checked request-by-request against their upstreams on mock servers. There are no prebuilt releases
yet — you build from source (below). Version 0.1.0; flags and the protocols may still change.

## Which program?

| program | reproduces | model provider | authentication | modes | size (Linux x64) |
|---|---|---|---|---|---|
| `minimal-harness-dsh` | [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) (dsh): 24 tools, subagents, plan mode, goals, skills | DeepSeek official API (default `deepseek-flash`), Claude (`--provider claude`), or Codex subscription (`--features chatgpt`) | `DEEPSEEK_API_KEY`, `claude login` / `ANTHROPIC_API_KEY`, or `login` (Codex) | `exec` `stdio` `mcp` | 815,352 B |
| `minimal-harness-codex` | [OpenAI Codex CLI](https://github.com/openai/codex) rust-v0.177.4 in code mode (the model writes JavaScript that calls the tools) | OpenAI Responses API (default `gpt-6.3-astra`) — or Codex subscription (`--provider codex\|chatgpt`) | `OPENAI_API_KEY` — or `login` (Codex OAuth) | `exec` `stdio` `mcp` | 1,320,456 B ¹ |
| `minimal-harness-agy` | Google Antigravity CLI 1.5.12: 10 tools (+3 when MCP servers are configured), subagents, `ask_question` | AGY Cloud Code subscription or public Gemini API (default `gemini-4-neon`) | `login` (AGY OAuth) or `GEMINI_API_KEY` | `exec` `stdio` `mcp` | 519,400 B |
| `minimal-harness-gemini` | [Gemini CLI](https://github.com/google-gemini/gemini-cli) (0.75 nightly): 7 tools, `GEMINI.md`, chat compression | public Gemini API (default model `gemini-4-neon`) | `GEMINI_API_KEY` (Google AI Studio) | `exec` only | 542,360 B |

¹ Over the 1 MB budget by design: code mode embeds QuickJS. Sizes are the budgeted release build
(nightly, see [Install](#install)); a plain `cargo install` gives larger files.

How to choose: pick the program whose upstream your model was trained with — `dsh` for DeepSeek
models, `codex` for OpenAI models (API key or ChatGPT plan), `agy` or `gemini` for Gemini models.
To use one as another agent's subagent or inside an app, you need `dsh`, `codex` or `agy`
(`minimal-harness-gemini` has no `stdio` / `mcp` mode yet).

Requests carry minimal-harness's default User-Agent (or the `antigravity/cli/…` User-Agent when
`minimal-harness-agy` uses AGY subscription OAuth) and can be overridden with `--user-agent` /
`MH_USER_AGENT`. Claude, Codex, and AGY subscription OAuth credentials are stored locally via
`mh-auth` (`~/.config/minimal-harness/<provider>/`, mode `0600`, lock-serialized refresh).

## Install

There are no prebuilt binaries and no GitHub Releases yet. You need a Rust toolchain
([rustup](https://rustup.rs)).

**Simplest (stable Rust, larger binaries):**

```sh
cargo install --locked --git https://github.com/hoveychen/minimal-harness minimal-harness-dsh
# likewise minimal-harness-codex, minimal-harness-agy, minimal-harness-gemini
```

The executables land in `~/.cargo/bin`. This build works the same, it is just bigger — e.g.
`minimal-harness-dsh` is 990,032 B on macOS arm64 this way.

**Small release build (what the sizes above are):** nightly Rust, with the standard library
rebuilt for size and panics that abort without unwinding (as `scripts/size.sh` builds):

```sh
rustup toolchain install nightly -c rust-src
RUSTFLAGS="-Zunstable-options -Cpanic=immediate-abort" \
  cargo +nightly install --locked --git https://github.com/hoveychen/minimal-harness minimal-harness-dsh \
  -Zbuild-std=std,panic_abort --target "$(rustc -vV | sed -n 's/^host: //p')"
```

(`--target` is required by `-Zbuild-std`; the line above picks your host triple.) On macOS arm64
this gives a 590,720 B `minimal-harness-dsh`. Downside: a panic aborts silently, without a message.

Platforms:

- **macOS** (arm64, x86_64): TLS via Security.framework, nothing else needed.
- **Linux** (x86_64, glibc): TLS via the system OpenSSL, loaded at run time — the machine needs
  `libssl.so.3` (or `libssl.so.1.1`), which most distributions ship by default (package `openssl` /
  `libssl3`). No OpenSSL headers are needed to build.
- **Windows** (x86_64): build for the GNU target, `x86_64-pc-windows-gnu`, with a MinGW-w64
  toolchain (MSYS2) or zig ([`cargo zigbuild`](https://github.com/rust-cross/cargo-zigbuild)).
  `minimal-harness-codex` cannot be built for the MSVC target (QuickJS needs `pthread.h` /
  `sys/time.h`); the other three are only built and size-checked for the GNU target too. TLS via
  SChannel. Example: `rustup target add x86_64-pc-windows-gnu`, then
  `cargo install --locked --git … minimal-harness-dsh --target x86_64-pc-windows-gnu`.

From a checkout: `cargo build --release -p minimal-harness-dsh` → `target/release/minimal-harness-dsh`.

## Authentication

| program | how | variables / flags |
|---|---|---|
| `dsh` | DeepSeek API key | `DEEPSEEK_API_KEY` (or `--api-key`); `DEEPSEEK_BASE_URL` / `--base-url` (default `https://api.deepseek.com/anthropic`) |
| `dsh` | Claude subscription / Anthropic API key | `minimal-harness-dsh claude login` (paste `code#state` from browser), then run with `--provider claude` (default model `claude-sonnet-4-6`). Manage accounts with `claude accounts\|refresh\|logout` (`~/.config/minimal-harness/claude`, `--account` / `MH_CLAUDE_ACCOUNT`). Or set `ANTHROPIC_API_KEY` / `--api-key` for API key mode. |
| `codex`, `dsh` (`--features chatgpt`) | Codex subscription (ChatGPT plan) | `minimal-harness-codex login` (localhost `1455` callback or `--manual` paste), then run with `--provider codex` (or `--provider chatgpt`, endpoint `https://chatgpt.com/backend-api/codex/responses`). Manage with `accounts`, `models`, `refresh`, `logout` (`~/.config/minimal-harness/codex`, `--account` / `MH_CODEX_ACCOUNT` / `MH_CHATGPT_ACCOUNT`). Details: [crates/mh-siwc/README.md](crates/mh-siwc/README.md). |
| `codex` | OpenAI API key | `OPENAI_API_KEY` (or `--api-key`); `OPENAI_BASE_URL` / `--base-url` (default `https://api.openai.com/v1`) |
| `agy` | AGY subscription OAuth | `minimal-harness-agy login` (paste callback code), then run with `--auth subscription` or default `--auth auto` (uses `GEMINI_API_KEY` if set, otherwise active AGY account; endpoint `https://daily-cloudcode-pa.googleapis.com`). Manage with `accounts`, `refresh`, `logout`, `models` (`~/.config/minimal-harness/agy`, `--account` / `MH_AGY_ACCOUNT`). |
| `agy`, `gemini` | Google AI Studio API key | `GEMINI_API_KEY` (or `--api-key`); `GOOGLE_GEMINI_BASE_URL` / `--base-url` (default `https://generativelanguage.googleapis.com`). |

Subscription login quickstart:

```sh
# Claude subscription (via dsh)
minimal-harness-dsh claude login
minimal-harness-dsh exec --provider claude "Summarize this repository"

# Codex subscription
minimal-harness-codex login
minimal-harness-codex exec --provider codex "Fix the failing test"

# AGY subscription
minimal-harness-agy login
minimal-harness-agy exec --auth subscription "Fix the failing test"
```

All subscription stores live under `~/.config/minimal-harness/<provider>/` (`0600` files, lock-serialized
refresh; override base dir with `MH_AUTH_HOME` or per-provider `MH_AUTH_CLAUDE_HOME` /
`MH_AUTH_CODEX_HOME` / `MH_AUTH_AGY_HOME`).

Common flags: `--model`, `--workdir` (default: current directory), `--effort`, `--llm-proxy URL`
(forward proxy for model traffic), `--user-agent UA` (`MH_USER_AGENT`), `--dump-requests FILE`
(append every request body as JSONL). `<program> help` lists all of them with their environment
variables.

## Use 1: run a task from the command line (`exec`)

```sh
cd my-project
DEEPSEEK_API_KEY=sk-... minimal-harness-dsh exec "What is in notes.txt?"
```

```sh
OPENAI_API_KEY=sk-...   minimal-harness-codex  exec --workdir ~/my-project "Fix the failing test"
GEMINI_API_KEY=...      minimal-harness-agy    exec "Fix the failing test ;; /compact"
GEMINI_API_KEY=...      minimal-harness-gemini exec --model gemini-4-neon "Fix the failing test"
```

There is no sandbox and no approval prompt: the agent reads, writes and runs shell commands in the
working directory with your user's permissions, as its upstream does in full-access mode. Run it
where that is acceptable (a container or a throwaway checkout if in doubt).

The agent works in the directory until it is done, then the program exits: 0 on success, 1 when the
turn failed (e.g. a rejected key — the reason is in `turn.failed`), 2 for bad usage (including no
API key set, reported on stderr before any request). Chain several prompts in one session with ` ;; `.

stdout is JSONL, one event per line. A real run (against a mock model; `item.delta` streaming lines
removed and the long tool output shortened):

```jsonl
{"type":"session.started","session_id":"session-a93ff5c2-50ca-3748-fd86-fd06e0f12668","harness":"dsh","model":"deepseek-flash"}
{"type":"turn.started","turn":1}
{"type":"item.completed","item":{"id":"rsn_1","type":"reasoning","text":"thinking 1..."}}
{"type":"usage","prompt_tokens":4364,"cache_hit_tokens":3927,"output_tokens":10}
{"type":"item.started","item":{"id":"toolu_1_0","type":"tool_call","name":"read","arguments":"{\"file_path\": \"notes.txt\"}"}}
{"type":"item.completed","item":{"id":"toolu_1_0","type":"tool_call","name":"read","arguments":"{\"file_path\": \"notes.txt\"}","output":"<path>…/notes.txt</path>\n<type>file</type>\n<content>\n1: hello world\n2: line two\n…","is_error":false}}
{"type":"item.completed","item":{"id":"rsn_2","type":"reasoning","text":"thinking 2..."}}
{"type":"item.completed","item":{"id":"msg_3","type":"agent_message","text":"notes.txt has two lines. "}}
{"type":"usage","prompt_tokens":4504,"cache_hit_tokens":4053,"output_tokens":10}
{"type":"turn.completed","usage":{"input_tokens":8868,"cached_input_tokens":7980,"output_tokens":20}}
```

- `item.delta` — streamed text, reasoning and tool arguments (`item_id`, `item_type`, `delta`).
- `item.started` / `item.completed` — a tool call starts / ends (with `output`, `is_error`);
  `item.completed` with `type: agent_message` or `reasoning` — a finished text block.
- `usage` per model request; `turn.completed` (with the turn's total usage) or `turn.failed`
  (`error.message`) ends the run. Others you may see: `retry`, `notice`, `compaction`, `offload`,
  `subagent.started`, `goal_round`, `system_update`, `error`. Diagnostics go to stderr.

The full list is in [docs/stdio-protocol.md](docs/stdio-protocol.md#events) and
`crates/mh-core/src/event.rs`. To get the final answer in a script, take the `text` of the last
`agent_message`, e.g. `… | jq -r 'select(.item.type=="agent_message") | .item.text' | tail -n 1`.

## Use 2: as another agent's subagent (`mcp`)

`<program> mcp` is an MCP server on stdin/stdout (for `dsh`, `codex`, `agy`). It offers two tools:

- **`run`** `{prompt, workdir?, effort?, plan?}` — starts a new session and returns once the task is
  done (including any subagents it started): the agent's final message plus
  `session_id: <id> (continue with the reply tool)`.
- **`reply`** `{session_id, prompt, effort?}` — continues that session.

Progress notifications are sent while it works, and cancelling the call interrupts the agent.

**Claude Code** — add it from the command line (stored in your local config) …

```sh
claude mcp add mh-dsh --env DEEPSEEK_API_KEY=sk-... -- minimal-harness-dsh mcp
```

… or check a `.mcp.json` into the project (`claude mcp add --scope project …` writes this; Claude
Code asks once before it starts a project server):

```json
{
  "mcpServers": {
    "mh-dsh": {
      "type": "stdio",
      "command": "minimal-harness-dsh",
      "args": ["mcp"],
      "env": { "DEEPSEEK_API_KEY": "sk-..." }
    }
  }
}
```

Claude Code then has the tools `mcp__mh-dsh__run` and `mcp__mh-dsh__reply`.

**Codex** — `~/.codex/config.toml`:

```toml
[mcp_servers.mh-dsh]
command = "minimal-harness-dsh"
args = ["mcp"]
env = { DEEPSEEK_API_KEY = "sk-..." }
tool_timeout_sec = 3600                   # run returns only when the task is done
default_tools_approval_mode = "approve"   # needed for `codex exec`, which cannot ask for approval
```

The server's working directory is where the agent works unless `run` passes `workdir`; add
`"--workdir", "/path"` (or any other flag from `help`) to `args` to fix it. With
`args = ["mcp", "--provider", "chatgpt"]` the subagent runs on your ChatGPT plan after a one-time
`minimal-harness-dsh login`.

A raw exchange (what the client sends and gets back, abbreviated):

```text
→ {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run","arguments":{"prompt":"What is in notes.txt?"}}}
← {"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"notes.txt has two lines. "},{"type":"text","text":"session_id: session-ab16c7c3-96d0-c895-5ec7-eb61c74fbb40 (continue with the reply tool)"}],"structuredContent":{"session_id":"session-ab16c7c3-96d0-c895-5ec7-eb61c74fbb40","text":"notes.txt has two lines. "},"isError":false}}
```

Details (progress, cancellation, protocol versions): [docs/stdio-protocol.md](docs/stdio-protocol.md#mcp-the-harness-as-a-subagent).

## Use 3: inside your own app (`stdio`)

`<program> stdio` (for `dsh`, `codex`, `agy`) keeps sessions open and speaks JSON-RPC 2.0, one
message per line on stdin/stdout. Start it as a child process; the events are the `exec` events,
delivered as `event` notifications. The shortest complete exchange — open a session, send one
message, read events until the turn is settled, shut down (a real run against a mock model,
`item.delta` lines and the session id shortened):

```text
→ {"jsonrpc":"2.0","id":1,"method":"session/start","params":{"workdir":"."}}
← {"jsonrpc":"2.0","id":1,"result":{"session_id":"session-7ec3…","harness":"dsh","model":"deepseek-flash","workdir":"/home/me/project","effort":"high"}}
→ {"jsonrpc":"2.0","id":2,"method":"turn/start","params":{"text":"Say hello"}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"state","state":{"busy":false,"plan":false,"review":null,"goal":null,"agents":[],"mcp_errors":[],"usage":{…}},"session_id":"session-7ec3…"}}
← {"jsonrpc":"2.0","id":2,"result":{"turn":1}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"turn.started","turn":1,"reason":"user","session_id":"session-7ec3…"}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"item.completed","item":{"id":"msg_2","type":"agent_message","text":"Hello from the mock. "},"session_id":"session-7ec3…"}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"usage","prompt_tokens":4361,"cache_hit_tokens":3924,"output_tokens":10,"session_id":"session-7ec3…"}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"turn.completed","turn":1,"usage":{"input_tokens":4361,"cached_input_tokens":3924,"output_tokens":10},"settled":true,"session_id":"session-7ec3…"}}
→ {"jsonrpc":"2.0","id":3,"method":"shutdown"}
← {"jsonrpc":"2.0","id":3,"result":{"ok":true}}
```

The same in Python:

```python
import json, subprocess

p = subprocess.Popen(["minimal-harness-dsh", "stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

def send(id, method, params=None):
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params or {}}) + "\n")
    p.stdin.flush()

def read_until(done):
    for line in p.stdout:
        msg = json.loads(line)
        item = msg.get("params", {}).get("item", {})
        if item.get("type") == "agent_message":
            print(item["text"])
        if done(msg):
            return msg

send(1, "session/start", {"workdir": "."}); read_until(lambda m: m.get("id") == 1)
send(2, "turn/start", {"text": "Say hello"})
read_until(lambda m: m.get("method") == "event"
           and m["params"]["type"] in ("turn.completed", "turn.failed") and m["params"].get("settled"))
send(3, "shutdown"); read_until(lambda m: m.get("id") == 3)
```

Wait for `settled: true`: a turn can complete while subagents still work, and another turn starts
on its own when they report back. Beyond this: attachments, interrupt, plan mode and plan review,
goals, several sessions per process, and resuming a session from its exported history — all in
[docs/stdio-protocol.md](docs/stdio-protocol.md).

agent-dongle is planned to run these programs as child processes over `stdio`; that integration is
not done yet.

## MCP servers for the agent (`--mcp-config`)

`dsh`, `codex` and `agy` can give the model tools from MCP servers (stdio or Streamable HTTP):
`--mcp-config FILE|URL` (env `MH_MCP_CONFIG`), in the usual `mcpServers` format, none by default:

```json
{"mcpServers": {"example": {"command": "python3", "args": ["/path/to/server.py"]}}}
```

```sh
DEEPSEEK_API_KEY=sk-... minimal-harness-dsh exec --mcp-config mcp.json "echo hi with the example server"
# stderr: minimal-harness: mcp(example): connected in 15 ms, 2 tools
```

Each harness shows them the way its upstream does: dsh as `mcp__<server>__<tool>` tools, agy through
`call_mcp_tool` (plus `list_resources` / `read_resource`), codex as `mcp__<server>` namespaces called
from JavaScript. `minimal-harness-gemini` has no `--mcp-config`.

## Computer use (optional `cua` feature)

Built with `--features cua` (any of the four programs; outside the 1 MB budget), a harness starts an
installed [Cua Driver](https://github.com/trycua/cua) and gives the model its tools (click, type,
screenshots, …). Nothing is downloaded: install the driver yourself.

```sh
cargo install --locked --git https://github.com/hoveychen/minimal-harness minimal-harness-dsh --features cua
DEEPSEEK_API_KEY=sk-... minimal-harness-dsh exec --cua-driver auto "Open Calculator and compute 12*34"
```

`--cua-driver auto|off|PATH` (env `MH_CUA_DRIVER`). Where the driver is looked for, permissions and
the per-harness tool shapes: [docs/cua.md](docs/cua.md).

## Development

Crate layout, size budget, request-comparison scripts and mock servers: [docs/development.md](docs/development.md).

## License

Dual-licensed under MIT or Apache-2.0, at your option. See `NOTICE` for the upstream projects whose
prompts and tool semantics are reproduced.
