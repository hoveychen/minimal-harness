#!/usr/bin/env bash
# Body comparison against openai/codex rust-v0.177.4 (`codex exec`, gpt-5.5, danger-full-access,
# features multi_agent/goals/tool_suggest/apps/plugins off): replays the mock script that produced
# crates/mh-harness-codex/tests/fixtures/codex-run{1,2}.jsonl (exec_command cat -> apply_patch ->
# done) through minimal-harness-codex in the same layout and diffs every request body byte for byte
# after scripts/codex_norm.py (client_metadata dropped; workspace path, date, timezone, uuids,
# Chunk ID, Wall time normalized).
#   run1: plain workspace; run2: git repository + $CODEX_HOME/AGENTS.md + project AGENTS.md;
#   unk: a model codex does not know (fallback prompt.md, no apply_patch, summary auto);
#   plan: update_plan on (`[features] update_plan`, prompt keeps the plan sections). unk/plan: one
#   request answered "done".
#
#   scripts/compare-codex.sh [run1|run2|unk|plan ...]      env: MH_BIN, PORT
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
here=$(cd "$(dirname "$0")/.." && pwd)
MH_BIN=${MH_BIN:-$here/target/release/minimal-harness-codex}
F=$here/crates/mh-harness-codex/tests/fixtures
PORT=${PORT:-18801}
C=/tmp/cdx
fail=0
for v in ${@:-run1 run2 unk plan}; do
  model=gpt-5.5; extra=(); script=script.json
  case $v in unk) model=mh-test-model; script=script-done.json ;; plan) extra=(--update-plan); script=script-done.json ;; esac
  rm -rf $C && mkdir -p $C/home $C/ws && printf 'hello world\n' > $C/ws/hello.txt
  if [ "$v" = run2 ]; then
    (cd $C/ws && git init -q)
    printf 'Global pref: use tabs.\n' > $C/home/AGENTS.md
    printf '# Proj\nAlways run make test.\n' > $C/ws/AGENTS.md
    mkdir -p $C/ws/src && printf 'x\n' > $C/ws/src/a.rs
  fi
  python3 -I "$here/scripts/codex_mock.py" $PORT "$F/$script" $C/mock.jsonl & mp=$!
  sleep 0.7
  (cd $C/ws && "$MH_BIN" exec --base-url http://127.0.0.1:$PORT/v1 --api-key fake --model $model ${extra[@]+"${extra[@]}"} \
    --codex-home $C/home --workdir $C/ws "Change world to codex in hello.txt" </dev/null) > $C/out.jsonl || true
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
