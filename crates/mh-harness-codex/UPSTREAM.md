# codex-like harness: what is reproduced, what differs

Upstream: [openai/codex](https://github.com/openai/codex), tag `rust-v0.177.4`
(commit `50c90d2e9294930c2a5ee77eb106498f1e2a096e`, Apache-2.0), checked against the released
`codex` 0.177.4 binary run as `codex exec --json --dangerously-bypass-approvals-and-sandbox` with
`-m gpt-6.3-astra` (codex's default, a code-mode-only model), trimmed with
`--disable multi_agent --disable goals --disable tool_suggest --disable apps --disable plugins
--disable sleep_tool` and config `[agents] enabled = false`, `web_search = "disabled"`,
`[skills.bundled] enabled = false`, `[tools.experimental_request_user_input] enabled = false`,
against a scripted mock Responses server (`scripts/codex_mock.py`, temporary `CODEX_HOME`).

Only **code mode** is implemented (codex's path for every current model; gpt-5.5's classic tool path
was removed). The model gets one `additional_tools` input item with the `functions` namespace:
the freeform `exec` (JavaScript), `wait` and `send_message_to_user_async`; the other tools are
nested tools the script calls through `tools.*`.

## Source

| here | codex |
|---|---|
| `src/upstream/gpt-6.3-astra.md` | `models-manager/models.json` gpt-6.3-astra `instructions_template`, rendered (from a captured request) |
| `src/upstream/code_mode_tools.json` | the `additional_tools` item's `tools` from captured requests (identical across captures) |
| `src/upstream/permissions.md` | `<permissions instructions>` for `danger-full-access` + `approval_policy = never` |
| `src/upstream/compact_prompt.md`, `compact_summary_prefix.md` | `core/templates/compact/*` |
| `prompt.rs` | `core/src/agents_md.rs`, `core/src/context/environment_context.rs`, `turn_context.rs::local_time_context` |
| `ids.rs` | `thread-context-ids` (uuid v7 item ids) |
| `wire.rs` | `core/src/client.rs::build_responses_request`, `codex-api` `ResponsesApiRequest`, `protocol/src/models.rs` `ResponseItem` serde order |
| `code_mode.rs`, `prelude.js` | `core/src/tools/code_mode/` (exec/wait handlers, output header), `code-mode-protocol/src/description.rs` (pragma), `code-mode-runtime/` (cells, `globals.rs`, `callbacks.rs`, `value.rs`, `timers.rs`, output collection), `utils/output-truncation` (`formatted_output`), `tools/handlers/{view_image,current_time,mcp_resource}.rs` (code mode results) |
| `tools.rs` | `tools/handlers/send_message_to_user_async.rs`, top-level dispatch |
| `exec.rs` | unified exec (`core/src/unified_exec/*`, `tools/handlers/unified_exec.rs`): PTY, sessions, yield times, truncation, `code_mode_result` |
| `apply_patch.rs` | `apply-patch` crate + `tools/handlers/apply_patch.rs` (25 upstream scenarios pass) |
| `agent.rs` | `session/turn.rs::run_turn`, `compact.rs` (inline auto-compaction) |
| `crates/mh-quickjs` | the JavaScript engine: QuickJS 2026-06-04 (Fabrice Bellard, MIT) behind a C shim, in place of codex's V8 |

## Reproduced (checked by `scripts/compare-codex.sh`, byte for byte after normalization)

- **cm-run1** (plain workspace, 7 requests) and **cm-run2** (git repository, `$CODEX_HOME/AGENTS.md`
  + project `AGENTS.md`, 7 requests): every request body identical. The script: `exec_command cat`
  and `store` → an `exec` with a `// @exec:` pragma running `apply_patch`, `text` of an object and
  `notify` → `load`, a failing nested call caught in JS, a thrown string → an `exec` that yields
  after 300 ms while a `setTimeout` is pending → `wait` on cell 4 → `send_message_to_user_async` →
  answer. Covered: the initial context (`additional_tools`, base instructions, permissions,
  AGENTS.md + `<environment_context>`, all v7 ids), replayed reasoning / message / custom and
  function calls in codex's field order, the code mode output (`Script completed|failed|running with
  cell ID n` header, `Wall time`, items, a lone header as a string), `Script error:` items, the
  nested-tool error text with serde's position, the `notify` item after the step's outputs, the
  `wait` result, `{"accepted":true}`, request envelope (`tool_choice`, `parallel_tool_calls: false`,
  `reasoning.context: all_turns`, `text.verbosity: low`, no `tools`).
- **cm-compact** (4 requests): the first response reports 250k tokens (over 90 % of 272k) → inline
  compaction mid-turn: the summary request (compaction prompt without an id), then the rebuilt history
  (new initial context inserted before the last real user message, summary last), then the turn goes
  on — identical.
- The `stdio` and `mcp` modes driven through the cm-run script send the same 7 bodies (checked once
  with a one-off driver, not a repo script).
- Normalized by the script: `client_metadata` (dropped, see below), workspace path, date, timezone,
  uuids (v7 ids are time-based), `Wall time`.

Checked against codex's runtime only through 27 JS probes (`text` of every value kind, errors,
`exit`, `notify`, `store`/`load`, `ALL_TOOLS`, `tools` keys, clock, MCP resource tools, imports,
timers, images, `yield_control`) and the unit tests in `code_mode.rs`; not part of the byte compare.

Not covered by captures (ported from source, unit-tested only): `context_length_exceeded` during
compaction (drop the oldest item and retry), `write_stdin`, `view_image`, `terminate`, retries
(5 stream retries, 200 ms × 2^(n-1) ± 10 %).

## Intentional differences

- **Identity**: `user-agent: minimal-harness-codex/<ver> (<os>; <arch>)`; codex's `originator`,
  `x-codex-*`, session/turn headers are not sent; `client_metadata` (installation id, turn metadata —
  codex telemetry) is not sent. Only `authorization`, `content-type`, `accept`, `user-agent`.
- **Providers**: OpenAI API key (`POST {base}/responses`) or the user's ChatGPT plan through Sign in
  with ChatGPT (`mh-siwc`, public Responses API, fields the preview rejects dropped). No codex client
  id, no `chatgpt.com/backend-api`. The plan route is not verified against the real server.
- **Models**: every model gets gpt-6.3-astra's instructions, tools and defaults (effort `low`,
  verbosity `low`, 272k context); codex has per-model instructions. Only the slug changes on the wire.
- **JavaScript engine**: QuickJS instead of V8. Error texts differ where the engines differ: syntax
  error messages, stack column numbers, `JSON.stringify` circular-structure messages (the prelude
  rewrites QuickJS stacks into V8's shape — `Error: msg\n    at f (exec_main.mjs:L:C)` — and
  `'x' is not defined` into `x is not defined`). No BigInt, Proxy, typed arrays, WeakRef (smaller
  engine); `audio()` throws "audio output is not supported"; `as_settled` / `stream_settled` are not
  provided.
- **Images**: `image()` items are sent as given; codex decodes and resizes them (and replaces an
  undecodable image with "image content omitted because it could not be processed").
  `view_image` returns the file bytes as `data:application/octet-stream` like codex, checked only by
  magic number.
- **Not reproduced texts**: pragma JSON syntax errors (serde's message), the error for an unsupported
  `image()` argument shape, `[Code Mode session output limit reached …]` (1 MiB+ per observation),
  `exec cell N already has an active observer`.
- **Inferred, not read**: `write_stdin` takes the exclusive tool lock (apply_patch too); the
  description of each `ALL_TOOLS` entry (built from the `exec` description's sections, namespace
  description inserted before the declaration — only the names were captured).
- **Tool calls run in order** (`parallel_tool_calls` is false in code mode anyway); nested calls of one
  cell run concurrently on threads.
- **Unified exec**: std threads instead of tokio; no shell snapshot, sandbox, approvals, hooks; an
  aborted session is killed and removed.
- **apply_patch**: no unified diff event; no sandbox.
- **send_message_to_user_async** is shown as a `notice` event.
- **Only one setting** is reproduced: `danger-full-access` + `approval_policy = never`; no sandbox
  modes, approvals, MCP servers (the MCP resource tools answer as with none configured), skills,
  memories, plugins, apps, subagents, goals, plan mode, hooks, `/review`, rollout files,
  `codex resume` (resume is mh's `session/history` → `session/start`: `{thread, items}` — the
  Responses items as sent; code mode cells and stored values do not survive it).
- Only `AGENTS.md` / `AGENTS.override.md` are read from `$CODEX_HOME`; `config.toml` is not.
