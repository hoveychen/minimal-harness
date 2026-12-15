# Upstream: Antigravity CLI (`agy`) 1.5.12

What this harness reproduces, where it comes from, what was cut and what is inferred.

## Source

Captured 2026-12-15 with mitmproxy from `agy -p … --dangerously-skip-permissions` runs (Gemini 4
Neon, effort medium; this account's template branch: `generic-system-prompt=true`, the other three
template experiments false): three one-shot runs (`out1`–`out3`), then five `--input-format
stream-json` sessions (`out4`–`out8`). `ref/gen.py` turns the capture (kept outside the repository)
into:

- `src/upstream/system.md` — the system prompt, with `{{…}}` slots the harness fills (OS, workspace,
  working directory, app data directory, conversation id, skills, MCP servers);
- `src/upstream/mcp_head.md` — the static head of `<mcp_servers>`;
- `src/upstream/tools.json` — the 13 kept tool declarations, verbatim (PascalCase arguments,
  OpenAPI upper-case types); `run_command`'s `Operating System` / `Shell` are filled at runtime;
- `src/upstream/checkpoint.md`, `checkpoint_on_demand.md` — the checkpoint (compaction) prompt and
  the on-demand tail `/compact` adds;
- `ref/agy-capture/<run>.{requests,replies}.json` — the captured inner requests and SSE replies with
  personal details replaced (`<HOME>`, `<APP_DATA_DIR>`, `<WS>`, `<CONV_ID>`, `<SUB_ID>`, …; the MCP
  servers by a neutral `example` server, personal skills by one `example-skill`; a path or id split
  across streamed chunks is joined into one chunk first). Runs:

  | run | capture | what |
  |---|---|---|
  | `edit` | out1 | read_file → edit_file → done |
  | `compact` | out2 | `/compact` of `edit` |
  | `tools` | out3 | read_file error, run_command, write_file, edit_file error |
  | `files` | out4 023–038 | read_file truncation + `ByteOffset`, empty file, directory, `StartLine` past the end; write_file overwrite, append |
  | `files2` | out4 065–071 | 800-line cap, line range, range past the end, `ByteOffset` past the range |
  | `bg` | out5 | background run_command, manage_task list / status / send_input / kill, `NotificationTimeoutSeconds`, completion and cancel messages |
  | `sub` | out6 | define_subagent, invoke_subagent, manage_subagents list / kill, send_message, idle reports; `sub` holds the echoer's own two requests |
  | `ask` | out8 | ask_question in `-p` (answered empty) |
  | `compact2` | out7 | edit + daemon task, `/compact`, one more turn (the `<CONTEXT_SUMMARY>` history) |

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
- history: thought text not replayed for a step with function calls, `thoughtSignature` kept on the
  part that carried it (a signature arriving on a trailing empty text part goes to the answer's text
  part: `Client::keep_empty_sig`); each function call is its own model content; a reply without
  calls replays its thoughts as one `{text, thought: true}` part (`sub` request 2);
- tool results: `{"output": "Created At: …\nCompleted At: …\n<body>"}`, failures `{"error":
  "Encountered error in tool execution: <msg>"}`; read_file / edit_file / write_file / run_command
  bodies and errors as captured, including read_file's `Partial read (lines S-E of T). Showing bytes
  O-P of N in this line range[, truncated at the 46080-byte limit. To read the rest …ByteOffset=P].`
  header, the bare `Showing lines 1-800 of 1000` at the line cap, `StartLine` past the end clamped to
  the last line, `File is empty`, `path is a directory, not a file`; write_file says `Created file.`
  for a new, an overwritten and an appended file;
- background tasks (`bg`): the unstamped `Tool is running as a background task with task id:
  <conv>/task-<step>` result (`<step>` is agy's trajectory step: user input, model response, tool
  call and system message each take one) with its `file://…/tasks/task-<step>.log`; manage_task list
  (`You have N background task(s) currently running:` + Go-JSON array), status (`Task / Status /
  Log / Log output / Last progress`), send_input and kill texts; the completion (HIGH), cancel (LOW)
  and `Background command is still running after Ns` (HIGH) messages; a message that arrives while
  a turn runs goes out appended to the next tool result, one that arrives after it opens a turn;
- subagents (`sub`): `define_subagent` / `invoke_subagent` (protojson `conversationId`,
  `logAbsoluteUri`, `workspaceUris`) / `manage_subagents` list and kill / `send_message` texts; the
  prompt reaches the subagent as a HIGH `<SYSTEM_MESSAGE>` from the parent; a defined type's
  prompt is `<Agent System Instructions>` + the root's `user_information`, `messaging`, `artifacts`,
  `guidelines`, `communication_style` + `<subagent_reminder>`; its tools (no Enable flags) in agy's
  order; the `Subagent <id> has gone idle. This was the subagent's most recent response: …` report;
- `ask_question` (`ask`): `A1: <answer>`; without a host that answers (`exec`) the answer is empty, as
  agy's `-p`;
- `/compact` (`compact`, `compact2`): the `/compact` user request, then the checkpoint prompt +
  on-demand tail, same system and tools; the history becomes one `<CONTEXT_SUMMARY>` user content:
  the summary head, `This summary was generated at <the /compact request's local time>`, the last
  ten user requests (`/compact` included), `# Previous Session Summary:` with the model's text, and
  `# Running Background Tasks` with each running task as protojson (`taskId`, `toolName`,
  `toolSummary`, `description`, `startTime` in microseconds, `stepIndex`, `logUri`, `isDaemon`).

The comparison replays the captured replies from `scripts/gemini_mock.py` (two reply streams for
`sub`; `bg` and `sub` hold some replies back so notifications land where they did) and requires
every request to be equal after normalization (paths, conversation ids, timestamps, OS/shell,
`Last progress: Ns`) and the intentional differences below, in both function-response modes.

## Intentional differences

- dropped tools: `schedule`, `search_web`, `run_workflow`, `swarm` (and the prompt's mentions:
  slash commands other than `/compact`, the `/goal` / `/schedule` examples now name `/compact`); a
  subagent also has no `generate_image` (agy's image backend);
- prompt cuts: `<conversation_transcript>` (agy's own transcript files), user-queued messages (a
  busy session refuses input; also in a subagent's `messaging`), the `research` and
  `image-generator` subagent types, agy's six built-in skills (`agy-customizations`,
  `antigravity-guide`, `run-workflow`, `swarm`, `swarm_monitor`, `swarm_pane`);
- no transcript files: `<CONTEXT_SUMMARY>` has no `# Conversation Logs` section, and the
  `logAbsoluteUri` / `transcript` paths agy reports point to files that are not written;
- MCP tools are always listed as lazy (no eager `mcp_<server>_<tool>` native tools); their schemas
  are written to `<appDataDir>/mcp/<server>/<tool>.json` at startup;
- function responses: role `user`, all responses of one step in one content (public API
  convention) — `--function-response-role model` gives agy's form (each in its own role-`model`
  content; whether the public API accepts that was not verified);
- `run_command` uses pipes, not a PTY: `\n` line ends, no terminal; `send_input` writes to stdin;
- the Cloud Code envelope (`project`, `requestId`, `model`, `userAgent`, `requestType`) and
  `labels` / `sessionId` are not sent;
- a function call without a signature gets gemini-cli's synthetic one (agy never needs it).

## Inferred / not verified

What the earlier version of this list inferred, and what became of it after the second capture:

| item | now |
|---|---|
| compacted history as `<COMPACTED_HISTORY>` + action log | **corrected**: `<CONTEXT_SUMMARY>` (compact2 request 5); `<COMPACTED_HISTORY>` in the binary belongs to a safety review, not compaction |
| read_file truncation / `ByteOffset` header, empty file, directory | **verified** (files 2–5, files2 2–5) |
| write_file `Overwrote file.` / `Appended to file.` | **corrected**: `Created file.` for all three (files 7–8); the binary has neither string |
| background-task result, completion message, list / status layout | **corrected** to the captured texts (bg 2–10): no stamp on the background result, id `<conv>/task-<step>`, Go-JSON list, `Last progress`; kill's cancel message is LOW and rides on the next tool result |
| subagent result lines, prompt as `<USER_REQUEST>`, report NORMAL from its id, type prompt = `SystemPrompt` alone, manage/define texts | **corrected** to the captured texts (sub): prompt as a HIGH `<SYSTEM_MESSAGE>` from the parent, idle report from `system` (HIGH), the prompt layout above |
| `ask_question` result | **verified** for one question (`A1: `, ask 2) |

Still inferred (not reachable in the capture):

- the automatic compaction threshold: 840,000 prompt tokens (agy's built-in checkpointer
  `max_token_limit`, with `token_threshold` 50000 and `max_user_requests` 10) — a capture would cost
  an 840k-token request;
- `<CONTEXT_SUMMARY>` sections agy enables (`include_subagent_snapshots`,
  `include_artifact_snapshots`) but which were empty here, and the separator between several
  running tasks (one task captured);
- manage_task status other than `DONE` (`RUNNING`, `CANCELED`…: agy's enum names), its `(%s)`
  read_file header variant (`Showing lines %d-%d of %d (%s)`, in the binary, never produced);
- write_file append inserts `\n` only when the file does not end with one (captured: `NEW` +
  `MORE` → `NEW\nMORE`; a file that already ends with a newline was not tried);
- the `self` subagent's prompt (the root's prompt + `<subagent_reminder>`), the tools the Enable
  flags grant and their order, `Workspace` other than `inherit` (refused), `Model` aliases
  (`--model-flash-lite` / `--model-flash` / `--model-pro`, unset: inherit);
- `ask_question` with several questions or multi-select (`A<n>: ` per question; how several choices
  join), and `A%d: User Skipped` (in the binary) for a skipped question;
- the empty manage_task / manage_subagents list texts;
- replaying thoughts for the root's call-free reply: captured for the subagent only (sub 2); the
  root's call-free replies in the capture carried no thoughts.
