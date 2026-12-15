#!/usr/bin/env bash
# Body comparison against openai/codex rust-v0.177.4 in code mode (`codex exec`, gpt-6.3-astra,
# --dangerously-bypass-approvals-and-sandbox; trimmed: `--disable multi_agent goals tool_suggest
# apps plugins sleep_tool`, config `[agents] enabled = false`, `web_search = "disabled"`,
# `[skills.bundled] enabled = false`, `[tools.experimental_request_user_input] enabled = false`):
# replays the mock scripts that produced crates/mh-harness-codex/tests/fixtures/codex-cm-*.jsonl
# through minimal-harness-codex in the same layout and diffs every request body byte for byte after
# scripts/codex_norm.py (client_metadata dropped; workspace path, date, timezone, uuids, Wall time
# normalized).
#   cm-run1 (script-cm-run.json): exec_command cat + store -> pragma'd apply_patch + text object +
#     notify -> load + failing nested call caught + thrown string -> yield after 300 ms + timer ->
#     wait on cell 4 -> send_message_to_user_async -> done; plain workspace.
#   cm-run2: the same in a git repository with $CODEX_HOME/AGENTS.md + project AGENTS.md.
#   cm-compact (script-cm-compact.json): the first response reports 250k tokens -> inline
#     compaction mid-turn (summary request, history rebuilt), then apply_patch and done.
#   cm-mcp (script-cm-mcp.json, prompt "Get the screen size"): two stdio MCP servers,
#     crates/mh-cua/tests/mock-cua-driver as cua-driver-mcp (with instructions) and
#     scripts/codex_mcp_mock.py as docs (none): the deferred `<tools>` namespaces in the permissions
#     message; calls (text, image, isError result), ALL_TOOLS' TypeScript declarations (comments,
#     enum/const, anyOf + $ref, outputSchema), structuredContent, a JSON-RPC error result, a
#     non-object argument; list/read resources and templates, their errors. codex had them in
#     config.toml `[mcp_servers.*]` (cua-driver-mcp with env CUA_DRIVER_RS_TELEMETRY_ENABLED and
#     CUA_DRIVER_RS_UPDATE_CHECK = "false"); minimal-harness-codex gets the same as --mcp-config.
#   cm-mcp-compact: cm-compact with those two servers (`<tools>` again in the rebuilt context).
#
#   scripts/compare-codex.sh [cm-run1|cm-run2|cm-compact|cm-mcp|cm-mcp-compact ...]   env: MH_BIN, PORT
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
here=$(cd "$(dirname "$0")/.." && pwd)
MH_BIN=${MH_BIN:-$here/target/release/minimal-harness-codex}
F=$here/crates/mh-harness-codex/tests/fixtures
PORT=${PORT:-18801}
C=/tmp/cdx
fail=0
for v in ${@:-cm-run1 cm-run2 cm-compact cm-mcp cm-mcp-compact}; do
  model=gpt-6.3-astra; extra=(); script=script-cm-run.json; prompt="Change world to codex in hello.txt"
  case $v in
    cm-compact|cm-mcp-compact) script=script-cm-compact.json ;;
    cm-mcp) script=script-cm-mcp.json; prompt="Get the screen size" ;;
  esac
  rm -rf $C && mkdir -p $C/home $C/ws && printf 'hello world\n' > $C/ws/hello.txt
  if [ "$v" = cm-run2 ]; then
    (cd $C/ws && git init -q)
    printf 'Global pref: use tabs.\n' > $C/home/AGENTS.md
    printf '# Proj\nAlways run make test.\n' > $C/ws/AGENTS.md
    mkdir -p $C/ws/src && printf 'x\n' > $C/ws/src/a.rs
  fi
  case $v in cm-mcp*)
    cat > $C/mcp.json <<J
{"mcpServers": {
  "cua-driver-mcp": {"command": "python3", "args": ["$here/crates/mh-cua/tests/mock-cua-driver", "mcp"],
    "env": {"CUA_DRIVER_RS_TELEMETRY_ENABLED": "false", "CUA_DRIVER_RS_UPDATE_CHECK": "false"}},
  "docs": {"command": "python3", "args": ["$here/scripts/codex_mcp_mock.py"]}}}
J
    extra=(--mcp-config $C/mcp.json) ;;
  esac
  python3 -I "$here/scripts/codex_mock.py" $PORT "$F/$script" $C/mock.jsonl & mp=$!
  sleep 0.7
  (cd $C/ws && "$MH_BIN" exec --base-url http://127.0.0.1:$PORT/v1 --api-key fake --model $model ${extra[@]+"${extra[@]}"} \
    --codex-home $C/home --workdir $C/ws "$prompt" </dev/null) > $C/out.jsonl || true
  kill $mp 2>/dev/null; wait $mp 2>/dev/null || true
  echo "== $v"
  python3 - "$F/codex-$v.jsonl" $C/mock.jsonl "$C" "$here/scripts" <<'PY' || fail=1
import json, sys
sys.path.insert(0, sys.argv[4])
from codex_norm import norm
import codex_norm
codex_norm.ws = ['/private' + sys.argv[3] + '/ws', sys.argv[3] + '/ws']
a = [l.strip() for l in open(sys.argv[1]) if l.strip()]
reqs = [json.loads(l) for l in open(sys.argv[2])]
b = [norm(r['body']) for r in reqs if r['method'] == 'POST']
hdr = [r['headers'] for r in reqs if r['method'] == 'POST']
ok = len(a) == len(b)
print('requests: codex %d, minimal-harness-codex %d' % (len(a), len(b)))
for i, (x, y) in enumerate(zip(a, b)):
    if x == y:
        print('  request %d: identical (%d bytes)' % (i + 1, len(y))); continue
    ok = False
    k = next((j for j in range(min(len(x), len(y))) if x[j] != y[j]), min(len(x), len(y)))
    print('  request %d: DIFF at byte %d\n    want: %s\n    got:  %s' % (i + 1, k, x[max(0, k-150):k+250], y[max(0, k-150):k+250]))
if hdr:
    print('  headers sent: %s' % ', '.join(sorted(k for k in hdr[0] if k not in ('host', 'content-length'))))
sys.exit(0 if ok else 1)
PY
done
exit $fail
