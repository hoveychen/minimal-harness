# Headless protocols: `stdio` and `mcp`

A harness binary has up to three headless modes (`minimal-harness-gemini` has `exec` only):

| mode | for | shape |
|---|---|---|
| `exec [flags] "prompt"` | one-shot runs, scripts | JSONL events on stdout, exits when done |
| `stdio [flags]` | a UI or host that keeps sessions open (dongle-agent as a child process) | JSON-RPC 2.0 on stdin/stdout |
| `mcp [flags]` | another agent that uses the harness as its subagent | MCP server on stdin/stdout |

`stdio` and `mcp` are implemented once in `crates/mh-headless` over the harness-agnostic
`mh_core::session::Session` trait; `minimal-harness-dsh`, `minimal-harness-codex` and
`minimal-harness-agy` serve both. Flags are the `exec` flags (`--workdir`, `--effort`, `--model`,
`--plan`, …; `--provider`, `--account` on codex, and on dsh with the `chatgpt` feature) and give the defaults for every session the process opens. Diagnostics go to stderr; stdout carries
protocol messages only.

Computer use: a binary built with the `cua` feature takes `--cua-driver auto|off|PATH`; a host that
manages its own Cua Driver copy (dongle-agent) passes its path. Every session the process opens then
has the driver's tools (MCP server `cua-driver-mcp`); a driver that fails to start shows on stderr
and leaves computer use off. See [cua.md](cua.md).

## Framing

Newline-delimited JSON: one JSON-RPC 2.0 message per line, UTF-8, no embedded newlines. Blank lines
are ignored; an unparsable line gets a `-32700` error with `id: null`. Requests are answered in the
order they arrive; notifications from the server may interleave with replies at any point.

---

## `stdio`: the session protocol (`mh-stdio/1`)

The client sends requests; the server answers each one and pushes `event` notifications. The server
sends no requests and expects no notifications.

```text
→ {"jsonrpc":"2.0","id":1,"method":"initialize"}
← {"jsonrpc":"2.0","id":1,"result":{"protocol":"mh-stdio/1","server":{"name":"minimal-harness-dsh","version":"0.1.0","harness":"dsh","model":"deepseek-…"}}}
→ {"jsonrpc":"2.0","id":2,"method":"session/start","params":{"workdir":"/repo"}}
← {"jsonrpc":"2.0","id":2,"result":{"session_id":"7f…","harness":"dsh","model":"…","workdir":"/repo","effort":"high"}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"state","state":{…},"session_id":"7f…"}}
→ {"jsonrpc":"2.0","id":3,"method":"turn/start","params":{"text":"Fix the failing test"}}
← {"jsonrpc":"2.0","id":3,"result":{"turn":1}}
← {"jsonrpc":"2.0","method":"event","params":{"type":"turn.started","turn":1,"reason":"user","session_id":"7f…"}}
← … item.delta / item.started / item.completed / usage …
← {"jsonrpc":"2.0","method":"event","params":{"type":"turn.completed","turn":1,"usage":{…},"settled":true,"session_id":"7f…"}}
```

One process can hold several sessions. When exactly one is open, `session_id` may be left out of every
method below; with more than one it is required (`-32602` otherwise).

### Methods

| method | params | result |
|---|---|---|
| `initialize` | — | `{protocol: "mh-stdio/1", server: {name, version, harness, model}}` (optional; no handshake is required) |
| `session/start` | `workdir?`, `effort?`, `interactive?` (default `true`), `title?` (default `false`), `plan?` (default `false`); resume: `history`, `session_id`, `cwd` | `{session_id, harness, model, workdir, effort}`; a `state` event follows the reply |
| `session/list` | — | `{sessions: [{session_id, harness, model, workdir, effort, busy}]}` |
| `session/state` | `session_id?` | the state object (below) |
| `session/history` | `session_id?` | `{session_id, workdir, cwd, history}` — what `session/start` takes to resume; `-32001` during a turn |
| `session/close` | `session_id?` | `{ok: true}`; stops its subagents and background jobs |
| `turn/start` | `session_id?`, `text`, `attachments?`, `effort?` | `{turn: n}` at once; the turn runs and reports through events. `-32001` while one runs, `-32004` for an empty message, a bad attachment or an unknown effort |
| `turn/interrupt` | `session_id?` | `{ok: true}`; the running turn ends with `turn.failed` (`error.message` = `已被用户中止`) |
| `plan/set` | `session_id?`, `active` (bool) | `{text}`: the line a UI shows (dsh `/plan`, `/plan off`) |
| `plan/review` | `session_id?`, `decision` (`approve` / `keep` / `dismiss`), `feedback?` (with `keep`) | `{ok}`: false when no review is open |
| `goal/set` | `session_id?`, `action` (`create` / `pause` / `resume` / `clear`), `objective` (with `create`) | the state object. `create` / `resume` start a goal round on an idle session; `pause` interrupts a running turn |
| `agent/interrupt` | `session_id?`, `agent_id` | `{ok: true}`; `-32003` for an unknown agent |
| `question/answer` | `session_id?`, `id` (of the `question` event), `answers`: one array of chosen option strings per question, in order (an empty array skips a question) | `{ok}`: false when no such question is open. `-32005` for harnesses without questions (only the agy-like harness asks: `ask_question`) |
| `shutdown` | — | `{ok: true}`; then the server closes every session and exits 0. EOF on stdin does the same |

`effort`: the harness's own values — dsh `off` / `low` / `high` / `max`; agy `off` / `minimal` / `low` /
`medium` / `high` / `xhigh` / `max`; codex `none` / `minimal` / `low` / `medium` / `high` / `xhigh` (and
`off`, `max`). `interactive: false` makes the session refuse
`exit_plan_mode` as `exec` does (no human to review a plan). `title: true` generates a title from the
first message (`title` event; dsh only, the others ignore it). `plan: true` starts in plan mode.

### Errors

| code | meaning |
|---|---|
| `-32700` / `-32601` / `-32602` | parse error / unknown method / bad params (also: no session, or several and no `session_id`) |
| `-32001` BUSY | a turn is running |
| `-32002` NO_SESSION | unknown `session_id` |
| `-32003` NOT_FOUND | unknown agent |
| `-32004` REJECTED | refused: empty message, bad attachment, unknown effort, goal action not possible, session id already open |
| `-32005` UNSUPPORTED | the harness has no such feature (plan mode and goals: dsh only; subagents: dsh and agy; questions: agy only) |

### Events

Every notification is `{"method": "event", "params": {…, "session_id"}}`. `params` are the objects
`exec` prints (see the table in `crates/mh-core/src/event.rs`), plus the session-level ones. `exec`
prints one `turn.started` / `turn.completed` per prompt and leaves out `reason`, `settled`, `state` and
the `turn` of `turn.completed` / `turn.failed`; here every busy period has its own:

| `type` | fields | when |
|---|---|---|
| `turn.started` | `turn`, `reason`: `user` (a `turn/start`), `wake` (the session woke on inbox notices: a subagent or background job finished), `goal` (a goal round) | a busy period starts |
| `item.delta` | `item_id`, `item_type` (`agent_message` / `reasoning` / `tool_call`), `delta`, `name` (tool call start) | streaming tokens and tool arguments |
| `item.completed` | `item: {id, type: agent_message / reasoning, text}` | a text/reasoning run ends |
| `item.started` / `item.completed` | `item: {id, type: tool_call, name, arguments[, output, is_error, images]}` | a tool call starts / ends |
| `item.updated` | `item: {id: todo_list, type: todo_list, items}` | the todo list changes |
| `usage` | `prompt_tokens`, `cache_hit_tokens`, `output_tokens` | one model request |
| `retry`, `notice`, `compaction`, `offload`, `system_update`, `goal_round`, `plan_review`, `error` | as in `exec` | |
| `subagent.started` | `agent`, `parent`, `label`, `fork`, `prompt` | a delegated subagent starts |
| `subagent.status` | `agent`, `status` (`running` / `idle`) | a subagent gets busy / idle |
| `turn.completed` | `turn`, `usage: {input_tokens, cached_input_tokens, output_tokens}` (this turn), `settled` | the busy period ends |
| `turn.failed` | `turn`, `error: {message}`, `settled` | the busy period ends on an error or an interrupt |
| `state` | `state` | after `session/start`, on plan/goal changes, between runs of one busy period and after it ends |
| `title` | `title` | the generated title (`title: true`) |
| `question` | `id`, `agent?`, `questions: [{question, options, is_multi_select}]` | the model asks the user (agy-like `ask_question`, only with `interactive: true`); the tool waits for `question/answer` (an interrupt ends the wait) |

Events of a subagent carry `"agent": "<id>"`; events without it belong to the main agent.

`settled: true` means nothing more will start on its own: no subagent running, no inbox notice pending,
no goal round due. A turn can complete with `settled: false` — the main agent answered while its
subagents still work — and a `turn.started{reason: "wake"}` follows when they report back. A client that
wants "the whole task is done" waits for `settled: true` (this is what the MCP server does).

State object (`session/state`, `state` event, `goal/set` result):

```json
{
  "busy": false,
  "plan": false,
  "review": null,
  "goal": {"id": "…", "objective": "…", "phase": "active", "rounds": 2, "max": 20, "armed": true, "blocked": ""},
  "agents": [{"id": "a1", "parent": "", "label": "…", "fork": false, "status": "idle"}],
  "mcp_errors": [{"server": "…", "error": "…"}],
  "usage": {"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0}
}
```

`review` is the plan text awaiting `plan/review` (null when none); `goal` is null without a goal
(`phase`: `active` / `paused` / `complete`);
`usage` is the session total.

### Attachments

`turn/start.attachments` is a list; attachments go before the text in the user message (dsh order).

- **Image** — normalized by the client, the shape dongle-agent's web UI uploads to `/api/attachments`:
  `{type: "image", name?, data, media, w, h, preview: {media, data, w, h}}`. `data` (base64) is the
  stored copy, `preview` the version sent to the model.
- **File** — `{type: "file", name, data}` (base64 content) or `{type: "file", path, name?}` (read by the
  server).

The server keeps the bytes in the session's attachment store; the model sees the same reference text as
in dsh. The client keeps its own copy for display — there is no method to fetch attachments back.

### Resume

1. `session/history` on the old session (between turns): `{session_id, workdir, cwd, history}`.
2. The host stores it however it likes.
3. Later, in any process: `session/start` with those four fields (`history`, `session_id`, `cwd`,
   `workdir`). The next request continues the old conversation (same message prefix, same session id
   header, so prompt caching keeps working).

Listing, searching and storing past sessions is the host's job.

### Mapping from dongle-agent's web API

| dongle-agent (`web.rs`) | `stdio` |
|---|---|
| `POST /api/sessions` | `session/start` |
| `POST /api/attachments`, then ids in `POST …/messages` | the upload body inline in `turn/start.attachments` |
| `POST …/messages` (text + attachments) | `turn/start` |
| `/plan`, `/plan off`, `/goal …` typed as messages | `plan/set`, `goal/set` (the client parses the slash command) |
| `POST …/stop` | `turn/interrupt` |
| `GET …/state` | `session/state`, `state` events |
| `POST …/plan` | `plan/set` |
| `POST …/plan-review` | `plan/review` |
| `POST …/goal` | `goal/set` |
| `POST …/agents/{id}/stop` | `agent/interrupt` |
| `GET …/events` (SSE) | `event` notifications (mapped `type` objects, not dongle's raw `t` events) |
| restore / persist of a session | `session/start{history}` / `session/history` |
| session title | `title` event |

Not covered (host concerns): the session list, search and storage; folder picker, portal, devices,
assets; `GET` of an uploaded image (the client keeps the bytes); the effort list beyond the four values.

---

## `mcp`: the harness as a subagent

An MCP server (stdio transport) with two tools, in the manner of `codex mcp-server`:

| tool | arguments | does |
|---|---|---|
| `run` | `prompt`, `workdir?`, `effort?`, `plan?` | starts a new session on the prompt and runs it until it **settles** (the turn, every subagent it started, any goal rounds) |
| `reply` | `session_id`, `prompt`, `effort?` | continues a session started by `run` the same way |

Result: `content` = the final message of the main agent, then a text block
`session_id: <id> (continue with the reply tool)`; `structuredContent: {session_id, text}`. A failed
or interrupted run has `isError: true` and a block `The agent stopped: <reason>`. Errors in the
arguments (empty prompt, unknown session, a session still busy with another call) come back as
`isError` results, not JSON-RPC errors. Sessions live as long as the server process.

- **Progress**: when the call has `_meta.progressToken`, the server sends `notifications/progress`
  with increasing `progress` and a `message`: first `session_id: <id>` (so a cancelled call can still be
  continued), then one line per step — tool calls (`name: arguments`), messages, subagent starts,
  retries, compaction, errors; subagent steps are prefixed `[<agent id>]`.
- **Cancellation**: `notifications/cancelled{requestId}` interrupts that call's turn; the call gets no
  response (as the spec asks). The session stays usable with `reply`.
- **Protocol revisions**:
  - stateful: `initialize` negotiates `2025-11-25`, `2025-06-18`, `2025-03-26` or `2024-11-05` (an
    unknown version gets the newest), then `tools/list`, `tools/call`, `ping`;
  - stateless `2026-07-28`: `server/discover` returns `supportedVersions`, `capabilities`, `serverInfo`
    (in `_meta`), `instructions`; any request with `_meta["io.modelcontextprotocol/protocolVersion"]`
    is served without a handshake, needs `_meta["io.modelcontextprotocol/clientCapabilities"]`
    (`-32602` otherwise), gets `-32022 {supported, requested}` for an unknown version, and its result
    carries `resultType: "complete"` and `_meta` serverInfo.

Claude Code example:

```json
{"mcpServers": {"mh": {"command": "minimal-harness-dsh", "args": ["mcp", "--workdir", "/repo"], "env": {"DEEPSEEK_API_KEY": "sk-…"}}}}
```

## Checks

- `cargo test -p mh-headless`: both servers over an in-memory stdin/stdout with a fake session.
- `scripts/stdio-mock.py`, `scripts/mcp-mock.py`: the real binary against dongle-agent's mock LLM
  (turn bodies identical to `exec`, busy, attachments, interrupt, plan, history and resume, title,
  goal rounds; `run` waiting for two subagents, progress, `reply`, cancellation, both MCP revisions).
  Build first: `cargo build -p minimal-harness-dsh`.
