# gemini-cli-like harness: what is reproduced, what differs

Upstream: [google-gemini/gemini-cli](https://github.com/google-gemini/gemini-cli) at commit
`a637190d501a37d2d25982944c2454512a9c1fee` (2026-12-14, `0.75.0-nightly.20261208.g47337ee16`),
Apache License 2.0. Nothing here calls, bundles or reverse-engineers any closed-source client; the
reference is gemini-cli's source and its own requests captured against a local mock server.

## Reproduced

**Requests** (`mh-provider-gemini`): `POST {base}/v1beta/models/{model}:streamGenerateContent?alt=sse`,
`x-goog-api-key`, body key order as `@google/genai` 1.30.0 serializes it, `systemInstruction` as a
`user` content, no `maxOutputTokens`, `generationConfig` from the `chat-base-3` alias (temperature 1,
topP 0.95, topK 64, `includeThoughts`, `thinkingLevel`). History rules from `geminiChat.ts`: thoughts
are not replayed, signatures stay on their part, the first function call of a model turn without a
signature gets `skip_thought_signature_validator`, `functionCall` keys `{id,args,name}`, all results
of one step go back as one user content (`{output}` / `{error}`), images nested in
`functionResponse.parts`, call ids `${name}_${Date.now()}_${n}`. Stream validation
(`InvalidStreamError` cases) and retries: 10 connection attempts 5 s→30 s ±30 %, `RetryInfo` hints,
`Retry-After` ignored, 4 mid-stream attempts 1/2/4 s.

**Prompt and context** (`src/upstream/` is gemini-cli's own rendering, captured verbatim):
- system prompt of the modern snippet set (non-interactive, YOLO, this tool set), plus
  `# Git Repository` inside a git work tree and `# Contextual Instructions (GEMINI.md)` with the
  global `~/.gemini/GEMINI.md`; 3+ newlines collapse to 2;
- tool declarations (`tools.json`) as gemini-cli sends them;
- first user content = `[<session_context>, prompt]`: date, platform, project temp dir
  (`~/.gemini/tmp/<slug>`, `projects.json` honoured), workspace dirs, `getFolderStructure` (BFS,
  200 items, `.gitignore` / `.geminiignore`, ICU-like collation), project GEMINI.md files
  (`<loaded_context><project_context>`), JIT GEMINI.md injection when a tool touches a subdirectory.

**Tools** (gemini-cli names, outputs and error texts): `list_directory`, `read_file`, `grep_search`,
`glob`, `replace`, `write_file`, `run_shell_command`; ajv-style argument errors, unknown-tool
Levenshtein hints, 64 KB output cap with the full text saved under
`<temp>/tool-outputs/session-<id>/<tool>__<callId>.txt`, shell output head/tail truncation
(`min(4 × remaining tokens, 40,000)` chars), `<untrusted_context>` wrapping, background PIDs, PGID,
`is_background`.

**Loop and compression**: one user content per prompt, function calls answered until a model turn
has none; compression at `lastPromptTokens ≥ 0.5 × 1,048,576`, `findCompressSplitPoint` (keep 30 %,
split only before a plain user content), snapshot request + "critically evaluate" probe with
gemini-cli's compression prompt (`upstream/compression.md`, verbatim), new history
`[user(session_context, snapshot), model("Got it. Thanks for the additional context!"), ...kept]`,
inflation check, `hasFailedCompressionAttempt`.

## Verification

- `scripts/compare-gemini.sh`: the same mock script (read_file → replace → done) through
  gemini-cli (fixtures `crates/mh-provider-gemini/tests/fixtures/gemini-cli-cap{4,5}.jsonl`) and
  through `minimal-harness-gemini`; all 3 request bodies identical in both layouts (plain workspace;
  git repository with global + project GEMINI.md). Normalized: call-id timestamps, the date line,
  `/private/tmp` → `/tmp`.
- Tool outputs: 172 function responses captured from gemini-cli replayed through
  `examples/replay.rs`. With ripgrep on PATH, 125 / 128 of the ripgrep-mode cases match exactly; the
  rest: ripgrep's multi-threaded file order (gemini-cli does not sort either, two runs differ), the
  invalid-regex message (Rust regex wording), and where the 64 KB cap cuts (the saved-file path is
  part of the budget, so it moves with the path length). The other 44 captures ran gemini-cli with
  ripgrep off and a 2 s shell inactivity timeout; 27 of their grep cases (`git grep` / system
  `grep` / JavaScript fallback formats) and 2 timeout cases differ by design, see below. Overall
  140 / 172 identical.

## Intentional differences

| area | gemini-cli | here | why |
|---|---|---|---|
| Gemini 4 models | `isGemini3Model` only matches `/^gemini-3/`: Gemini 4 gets the legacy prompt / tool set and no `thinkingLevel` | Gemini 3+ (incl. 4) use the modern set and `thinkingLevel` | Gemini 4 is the target model; the legacy branch is meant for 2.x |
| Tool execution | independent calls of one turn run in parallel (same-path edits serialized) | in order | simpler; results go back in call order either way |
| grep | ripgrep, else `git grep`, system `grep`, JavaScript scan | ripgrep on PATH, else an in-process regex scan (Rust `regex-lite`) | size budget; the pattern is validated with Rust regex syntax, not `new RegExp` |
| Shell | inactivity timeout from settings (default 300 s) | fixed 300 s | no settings.json |
| settings.json | read | not read; flags / env instead | headless binary |
| GEMINI.md | `@path` imports expanded | not expanded | unverified upstream format (not captured) |
| Date in session context | user's locale | en-US | no ICU |
| `projects.json` | registers the project | read only | the harness does not write to `~/.gemini` beyond tool-output files |
| Compression | `generateContent` on a `chat-compression-*` alias (unknown models → `gemini-3-pro-preview`); `truncateHistoryToBudget` (50k-token function-response budget); token count of the new history via the API | streams on the session's model with its chat config; no budget truncation; local estimate (ASCII ¼, other 1.5 tokens per char) for the inflation check | one model per session; size budget |
| Tool-output masking / collapsing of old results | every turn (50k / 256 KiB thresholds) | not done | rarely reached in headless runs; size budget |
| Loop detection | repeated tool calls / text chanting / LLM check, "System: Potential loop detected…" | not done | not needed for the reproduced request shapes; candidate for later |
| Invalid stream nudges | `NO_RESPONSE_TEXT` / `THINKING_ONLY_RESPONSE` retries append a `[System: …]` nudge | retries resend the same request | nudge text not wired through the provider seam yet |
| Exhausted invalid stream | error event, exit 0 | `turn.failed`, exit 1 | headless callers need the failure |
| Turn limit | `maxSessionTurns` unlimited by default | 100 model requests per prompt | guard against runaway loops |
| read_file mime table | `mime` package | short built-in table (common image, pdf, audio and video extensions) | size |
| User-Agent | `GeminiCLI/<version>/<model> (...)` | `minimal-harness-gemini/<version> (<os>; <arch>)` | do not impersonate another client |
| Auth | API key, Vertex, Google login | API key only; Vertex and subscription OAuth are enum slots | Google's subscription pool is limited to named applications; Ultra subscribers can claim the monthly API credit in AI Studio and use an API key |

## Trimmed tools

Not included: `web_fetch`, `google_web_search` (network tools outside the coding loop; size),
`read_many_files` (covered by `read_file` + `glob`), `write_todos`, `update_topic`,
`enter_plan_mode` / `exit_plan_mode`, `ask_user` (interactive), `invoke_agent` / sub-agents,
`activate_skill`, the tracker tools, background-process tools, MCP resource tools,
`get_internal_docs`, `complete_task`. The system prompt and declarations were captured with exactly
the seven tools above enabled, so neither mentions the missing ones.
