# Upstream: Antigravity CLI (`agy`) 1.5.12

What this harness reproduces, where it comes from, what was cut and what is inferred.

## Source

Captured 2026-12-15 with mitmproxy from three `agy -p … --dangerously-skip-permissions` runs
(Gemini 4 Neon, effort medium; this account's template branch: `generic-system-prompt=true`, the
other three template experiments false). `ref/gen.py` turns the capture (kept outside the
repository) into:

- `src/upstream/system.md` — the system prompt, with `{{…}}` slots the harness fills (OS, workspace,
  working directory, app data directory, conversation id, skills, MCP servers);
- `src/upstream/mcp_head.md` — the static head of `<mcp_servers>`;
- `src/upstream/tools.json` — the 13 kept tool declarations, verbatim (PascalCase arguments,
  OpenAPI upper-case types); `run_command`'s `Operating System` / `Shell` are filled at runtime;
- `src/upstream/checkpoint.md`, `checkpoint_on_demand.md` — the checkpoint (compaction) prompt and
  the on-demand tail `/compact` adds;
- `ref/agy-capture/{edit,tools,compact}.{requests,replies}.json` — the captured inner requests and SSE
  replies with personal details replaced (`<HOME>`, `<APP_DATA_DIR>`, `<WS>`, `<CONV_ID>`, …; the
  MCP servers by a neutral `example` server, personal skills by one `example-skill`).

The texts are embedded verbatim in the binary (the owner accepted the copyright question).
Requests go to the public Gemini API with an API key (`mh-provider-gemini`); no Cloud Code
endpoint, no agy OAuth, and the user agent is `minimal-harness-agy/<version>`.

## Reproduced (checked by `scripts/compare-agy.sh`)

- body: `contents`, `systemInstruction` (role `user`), one `{functionDeclarations:[…]}` object per
  tool, `generationConfig {maxOutputTokens 262144 (checkpoint: 32768), thinkingConfig
  {includeThoughts: true, thinkingLevel}}`; effort → thinking level (off/minimal → MINIMAL, low,
  medium, else HIGH);
- user message: `<USER_REQUEST>` + `<ADDITIONAL_METADATA>` (local time with offset); the first one
  also carries the `Model Selection` `<USER_SETTINGS_CHANGE>`;
- history: thought text never replayed, `thoughtSignature` kept on the part that carried it (a
  signature arriving on a trailing empty text part goes to the answer's text part:
  `Client::keep_empty_sig`); each function call is its own model content;
- tool results: `{"output": "Created At: …\nCompleted At: …\n<body>"}`, failures `{"error":
  "Encountered error in tool execution: <msg>"}`; read_file / edit_file / write_file / run_command
  bodies and errors as captured;
- `/compact`: the `/compact` user request, then the checkpoint prompt + on-demand tail, same system
  and tools.

The comparison replays the captured replies from `scripts/gemini_mock.py` and requires every
request to be equal after normalization (paths, conversation id, timestamps, OS/shell) and the
intentional differences below, in both function-response modes.

## Intentional differences

- dropped tools: `schedule`, `search_web`, `run_workflow`, `swarm` (and the prompt's mentions:
  slash commands other than `/compact`, the `/goal` / `/schedule` examples now name `/compact`);
- prompt cuts: `<conversation_transcript>` (agy's own transcript files), user-queued messages (a
  busy session refuses input), the `research` and `image-generator` subagent types, agy's six
  built-in skills (`agy-customizations`, `antigravity-guide`, `run-workflow`, `swarm`,
  `swarm_monitor`, `swarm_pane`);
- MCP tools are always listed as lazy (no eager `mcp_<server>_<tool>` native tools); their schemas
  are written to `<appDataDir>/mcp/<server>/<tool>.json` at startup;
- function responses: role `user`, all responses of one step in one content (public API
  convention) — `--function-response-role model` gives agy's form (each in its own role-`model`
  content; whether the public API accepts that was not verified);
- `run_command` uses pipes, not a PTY: `\n` line ends, no terminal; `send_input` writes to stdin;
- the Cloud Code envelope (`project`, `requestId`, `model`, `userAgent`, `requestType`) and
  `labels` / `sessionId` are not sent;
- a function call without a signature gets gemini-cli's synthetic one (agy never needs it);
- `ask_question` works only with a host that answers (`stdio`, `interactive`); `exec` refuses it.

## Inferred / not verified

Not in the capture; built from strings in the agy binary or by analogy:

- the compacted history layout (`<COMPACTED_HISTORY>` with agy's preamble, then initial request,
  checkpoint summary, user messages, a one-line action log, and agy's `# Running Background Tasks`
  section) and the automatic threshold (840,000 prompt tokens, agy experiment `claude-1m_840k`);
- `read_file` truncation / `ByteOffset` header detail, empty files, directories; no media output;
- `write_file` overwrite / append texts (`Overwrote file.`, `Appended to file.`);
- the background-task texts: the immediate result of a command that went to the background, the
  completion `<SYSTEM_MESSAGE>`, the `manage_task` list/status layout (the table header, the
  `Input sent to task %q.` / `Task %q cancelled.` / error strings are agy's);
- subagents: the `invoke_subagent` result lines, how the prompt reaches the subagent (as its
  `<USER_REQUEST>`), its report to the parent (a `<SYSTEM_MESSAGE>` from its conversation id,
  priority NORMAL), `define_subagent` types (their system prompt is `SystemPrompt` alone), the
  `manage_subagents` and `define_subagent` result texts; `Workspace` other than `inherit` is refused;
  `Model` aliases map to `--model-flash-lite` / `--model-flash` / `--model-pro` (unset: inherit);
- the `ask_question` result text.
