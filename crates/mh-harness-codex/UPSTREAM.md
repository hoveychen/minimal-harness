# codex-like harness: what is reproduced, what differs

Upstream: [openai/codex](https://github.com/openai/codex), tag `rust-v0.177.4`
(commit `50c90d2e9294930c2a5ee77eb106498f1e2a096e`, Apache-2.0), checked against the released
`codex` 0.177.4 binary run as `codex exec --json --dangerously-bypass-approvals-and-sandbox` with
`-m gpt-5.5 --disable multi_agent --disable goals --disable tool_suggest --disable apps --disable plugins`
against a scripted mock Responses server (`scripts/codex_mock.py`, temporary `CODEX_HOME`).

## Source

| here | codex |
|---|---|
| `src/upstream/gpt-5.5.md` | `models-manager/models.json` gpt-5.5 `instructions_template` |
| `src/upstream/prompt.md` | `models-manager/prompt.md` (models codex has no entry for) |
| `src/upstream/permissions.md` | `<permissions instructions>` for `danger-full-access` + `approval_policy = never` |
| `src/upstream/compact_prompt.md`, `compact_summary_prefix.md` | `core/templates/compact/*` |
| `src/upstream/tools.json` | tool declarations from captured requests (identical across captures) |
| `prompt.rs` | `prompts/src/update_plan_instructions.rs`, `core/src/agents_md.rs`, `core/src/context/environment_context.rs`, `turn_context.rs::local_time_context` |
| `ids.rs` | `thread-context-ids` (uuid v7 item ids, v5 content id of the base instructions) |
| `wire.rs` | `core/src/client.rs::build_responses_request`, `codex-api` `ResponsesApiRequest`, `protocol/src/models.rs` `ResponseItem` serde order |
| `exec.rs` | unified exec (`core/src/unified_exec/*`, `tools/handlers/unified_exec.rs`): PTY, sessions, yield times, output header, truncation |
| `apply_patch.rs` | `apply-patch` crate + `tools/handlers/apply_patch.rs` (25 upstream scenarios pass) |
| `tools.rs` | `tools/handlers/{plan,view_image}.rs` |
| `agent.rs` | `session/turn.rs::run_turn` (classic path), `compact.rs` (inline auto-compaction) |

## Reproduced (checked by `scripts/compare-codex.sh`, byte for byte after normalization)

- **run1** (plain workspace, 3 requests: `exec_command cat` → `apply_patch` → answer) and **run2**
  (git repository, `$CODEX_HOME/AGENTS.md` + project `AGENTS.md`, 3 requests): every request body
  identical: base instructions as `input[0]` developer message with codex's content-addressed id,
  permissions message, AGENTS.md + `<environment_context>` user message, user prompt, replayed
  reasoning / function_call / custom_tool_call items in codex's field order, `function_call_output` /
  `custom_tool_call_output` texts (unified exec header, apply_patch summary), tool declarations and
  order, `reasoning` / `text` / `include` / `prompt_cache_key` / `store` / `parallel_tool_calls`.
- **unk** (a model codex does not know: fallback `prompt.md`, no apply_patch, `reasoning.summary:
  "auto"`, no `text`) and **plan** (`update_plan` on: tool inserted after write_stdin, prompt keeps the
  planning sections): first request identical.
- Unit test: base-instructions id for the captured thread id equals codex's
  (`msg_49bc6a6f-1c13-5696-8281-edf1e237cb97`).
- Normalized by the script: `client_metadata` (dropped, see below), workspace path, date, timezone,
  uuids (v7 ids are time-based), unified exec `Chunk ID` and `Wall time`.

Not covered by captures (ported from source, unit-tested only): inline compaction (trigger at 90 % of
the context window, summary request, rebuilt history: real user messages newest-first within 20,000
tokens, initial context before the last real user message, summary last), `context_length_exceeded`
during compaction (drop the oldest item and retry), `view_image`, `write_stdin`, retries
(5 stream retries, 200 ms × 2^(n-1) ± 10 %).

## Intentional differences

- **Identity**: `user-agent: minimal-harness-codex/<ver> (<os>; <arch>)`; codex's `originator`,
  `x-codex-*`, session/turn headers are not sent; `client_metadata` (installation id, turn metadata —
  codex telemetry) is not sent. Only `authorization`, `content-type`, `accept`, `user-agent`.
- **Providers**: OpenAI API key (`POST {base}/responses`) or the user's ChatGPT plan through Sign in
  with ChatGPT (`mh-siwc`, public Responses API). No codex client id, no `chatgpt.com/backend-api`.
  On the plan route the tools are grouped in one `namespace` ("functions") as the preview requires;
  not verified against the real server.
- **Code mode not reproduced**: in 0.177.4 every models.json model except gpt-5.5 (default
  `gpt-6.3-astra`) is `code_mode_only` + `responses_lite` (one custom `exec` tool taking JavaScript,
  run by an embedded V8/QuickJS-class runtime). Those models run here on the classic path with the
  fallback prompt. An embedded JS engine does not fit the 1 MiB budget (QuickJS measured +504–762 KB).
- **Tool calls run in order**; codex runs parallel-safe calls concurrently (outputs are recorded in
  call order either way, so the requests match).
- **Unified exec**: std threads instead of tokio; output truncation fixed at `Tokens(10000)` (codex's
  model-dependent policy; unknown models use `Bytes(10000)`); no shell snapshot, sandbox, approvals,
  hooks; an aborted session is killed and removed; argument errors lack serde's `at line L column C`.
- **apply_patch**: freeform input only (no `bash -lc apply_patch <<EOF` interception); no unified
  diff event; no sandbox.
- **view_image**: the data URL carries the sniffed MIME type and the original bytes; codex sends
  `application/octet-stream` and resizes/re-encodes in history. Models without image input are not
  detected (codex answers "view_image is not allowed because you do not support image inputs").
- **update_plan** emits mh's `todos` event (codex: `PlanUpdate`).
- **Only one setting** is reproduced: `danger-full-access` + `approval_policy = never`; no sandbox
  modes, approvals, MCP servers, skills, memories, plugins, apps, subagents, goals, plan mode, hooks,
  `/review`, rollout files, `codex resume` (resume is mh's `session/history` → `session/start`:
  `{thread, items}` — the Responses items as sent, so a resumed thread keeps its ids and cache key).
- Only `AGENTS.md` / `AGENTS.override.md` are read from `$CODEX_HOME`; `config.toml` is not.
