#!/usr/bin/env bash
# Body comparison against dongle-agent (acceptance 1): the same mock LLM script, the same prompt
# and the same initial workspace, once through dongle-agent and once through minimal-harness-dsh;
# then dongle's tools/compare_bodies.py pairs the agent-loop requests and diffs them.
#
#   scripts/compare-dongle.sh [OUT_DIR]
# env: DONGLE_DIR (default ~/workspace/agent-dongle/agent), DONGLE_BIN, MH_BIN
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
DONGLE_DIR=${DONGLE_DIR:-$HOME/workspace/agent-dongle/agent}
DONGLE_BIN=${DONGLE_BIN:-$DONGLE_DIR/target/release/dongle-agent}
MH_BIN=${MH_BIN:-$here/target/release/minimal-harness-dsh}
OUT=${1:-$(mktemp -d)}
PROMPT="Fix the typo in notes.txt: change 'line two' to 'line 2'."
mkdir -p "$OUT"

ws() { # fresh workspace: notes.txt (two lines) + src/main.rs
  rm -rf "$1"; mkdir -p "$1/src"
  printf 'hello world\nline two\n' > "$1/notes.txt"
  printf 'fn main() {\n    println!("hi");\n}\n' > "$1/src/main.rs"
  (cd "$1" && pwd -P)
}

run() { # name port cmd...
  local name=$1 port=$2; shift 2
  rm -rf "$OUT/$name"
  python3 "$DONGLE_DIR/tools/mock_llm.py" --port "$port" --out "$OUT/$name" --script "$DONGLE_DIR/ref/compare/mock_script.json" >"$OUT/$name.mock.log" 2>&1 &
  local mock=$!
  for _ in $(seq 50); do nc -z 127.0.0.1 "$port" 2>/dev/null && break; sleep 0.1; done
  "$@" >"$OUT/$name.stdout" 2>"$OUT/$name.stderr" || echo "$name exited $?" >&2
  kill $mock 2>/dev/null || true; wait $mock 2>/dev/null || true
}

WS_D=$(ws "$OUT/ws-dongle"); WS_M=$(ws "$OUT/ws-mh")
run dongle 18431 env -u DEEPSEEK_API_KEY -u DEEPSEEK_BASE_URL "$DONGLE_BIN" run --base-url http://127.0.0.1:18431 --api-key sk-fake --proxy none --cua-driver off --mcp-config off --workdir "$WS_D" "$PROMPT"
run mh 18432 env -u DEEPSEEK_API_KEY -u DEEPSEEK_BASE_URL "$MH_BIN" exec --base-url http://127.0.0.1:18432 --api-key sk-fake --workdir "$WS_M" "$PROMPT"

echo "== workspaces after the run"; diff -r "$WS_D" "$WS_M" && echo identical
echo "== exec stdout is JSONL"; python3 -c 'import json,sys; n=0
for l in open(sys.argv[1]): json.loads(l); n+=1
print(n, "lines, all valid JSON")' "$OUT/mh.stdout"
echo "== headers (dongle vs ours, first agent request)"
python3 - "$OUT/dongle" "$OUT/mh" <<'PY'
import glob, json, sys
def first(d):
    for f in sorted(glob.glob(d + "/req*.json")):
        j = json.load(open(f))
        if j["body"].get("tools"): return j
a, b = first(sys.argv[1]), first(sys.argv[2])
print("path:", a["path"], "|", b["path"])
for k in sorted(set(a["headers"]) | set(b["headers"])):
    va, vb = a["headers"].get(k), b["headers"].get(k)
    if k.lower() == "x-deepseek-harness-session-id": va, vb = va and "<id>", vb and "<id>"
    print(("  " if va == vb else "≠ ") + k + ":", va, "|", vb)
PY
echo "== bodies"
python3 "$DONGLE_DIR/tools/compare_bodies.py" "$OUT/dongle" "$OUT/mh" --ws-dsh "$WS_D" --ws-ours "$WS_M"
