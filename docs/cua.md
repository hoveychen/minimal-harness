# Computer use (`cua` feature)

Computer use is [Cua Driver](https://github.com/trycua/cua) (`cua-driver`, Cua AI's signed and
notarized app on macOS, `cua-driver-rs` archives on Windows / Linux) running as an MCP server over
stdio (`cua-driver mcp`). The harness does not drive the screen itself: it starts the driver and
gives the model the driver's tools (63 in 0.73.7: `get_desktop_state`, `click`, `press_key`, `run_steps`,
`list_apps`, browser tools, …).

It is optional and outside the 1 MiB budget: the default builds carry none of it.

```sh
cargo build --release -p minimal-harness-dsh --features cua      # also minimal-harness-gemini, -agy, -codex
FEATURES=cua scripts/size.sh                                       # sizes with it
```

| binary | feature | how the model sees the driver |
|---|---|---|
| `minimal-harness-dsh` | `cua` | dsh: one tool per driver tool, `mcp__cua-driver-mcp__<tool>`, sorted with the rest; the server's instructions as `### MCP server: cua-driver-mcp`; the MCP resource tools |
| `minimal-harness-gemini` | `cua` (turns on `mh-harness-gemini/mcp`) | gemini-cli: `mcp_cua-driver-mcp_<tool>` after the built-in tools, text results in `<untrusted_context>`, images nested in the function response |
| `minimal-harness-agy` | `cua` | agy: the server and its tool names in `<mcp_servers>`, schemas under `<app-data-dir>/mcp/cua-driver-mcp/`, calls through `call_mcp_tool` |
| `minimal-harness-codex` | `cua` | codex code mode: a deferred namespace, not tools — `- mcp__cua_driver_mcp: <first line of the server's instructions>` in the `<tools>` fragment of the permissions message; the script finds `tools.mcp__cua_driver_mcp__<tool>` in `ALL_TOOLS` (TypeScript declaration, server instructions) and awaits it inside `exec`; results `{content, structuredContent?, isError?}`; the MCP resource tools |

## Which driver

`--cua-driver auto|off|PATH` (env `MH_CUA_DRIVER`, default `auto`), in every mode (`exec`, `stdio`,
`mcp`):

- `auto`: the first executable of — macOS: `/Applications/CuaDriver.app`, agent-dongle's copy
  (`~/Library/Application Support/Agent Dongle/CuaDriver.app`), `~/Applications/CuaDriver.app`,
  `~/.local/bin/cua-driver`; Windows / Linux: agent-dongle's download
  (`%LOCALAPPDATA%\Agent Dongle\cua-driver\`, `$XDG_DATA_HOME/agent-dongle/cua-driver/`); then
  `cua-driver` on `PATH`. None found: no computer use, nothing printed.
- `off`: none.
- a path: that executable. A host that manages the driver (dongle-agent running the harness over
  `stdio`) passes its own copy.

The driver is started once per process, at the first session, and shared by every session and
subagent; its server name `cua-driver-mcp` is then reserved (an `--mcp-config` entry of that name is
refused). Every driver process gets `CUA_DRIVER_RS_TELEMETRY_ENABLED=false` and
`CUA_DRIVER_RS_UPDATE_CHECK=false`. Nothing is downloaded: install the driver
(`/Applications/CuaDriver.app` from Cua's release, or `cua-driver` on PATH) or let the host do it.

## Permissions

macOS: Accessibility and Screen Recording, granted to **CuaDriver.app**, not to the harness or its
terminal (macOS keys the grants on the app's code identity, so one grant serves every run). Check
with `cua-driver permissions status`, grant with `cua-driver permissions grant`. Because of that the
driver's daemon must be the app's own process: for a driver inside a `.app` bundle (a symlink to one
included) the harness starts the daemon through LaunchServices (`open -n -g -a <app> --args serve`)
unless `cua-driver status` says one runs, then connects `cua-driver mcp` to it. Windows / Linux:
no grants.

## Checks without the app

`crates/mh-cua/tests/mock-cua-driver` stands in for `cua-driver` (`status`, `mcp` with four of its
tools and fixed answers, calls logged to `$MOCK_CUA_LOG`). `cargo test -p mh-cua` registers it as the
host server and checks that every session has it, its tools are callable, the quiet environment
reaches it and its name is reserved. `scripts/cua-demo.py` runs each binary's `exec` (dsh, gemini, agy, codex) on a mock LLM
whose first reply calls `get_screen_size`, against the mock driver or, with `--driver auto`, the
installed one.
