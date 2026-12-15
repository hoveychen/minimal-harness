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

## License

Dual-licensed under MIT or Apache-2.0, at your option. See `NOTICE` for the upstream projects whose
prompts and tool semantics are reproduced.
