#!/usr/bin/env bash
# Body comparison against gemini-cli @ a637190: replays the mock LLM script that produced
# crates/mh-provider-gemini/tests/fixtures/gemini-cli-cap{4,5}.jsonl (read_file -> replace -> done)
# through minimal-harness-gemini in the same workspace layout (/tmp/cap/{ws,home}) and diffs every
# request body byte for byte. Normalized: call-id timestamps, the date line, /private/tmp -> /tmp.
#   cap4: plain workspace; cap5: git repository + global and project GEMINI.md.
#
#   scripts/compare-gemini.sh [cap4|cap5 ...]      env: MH_BIN, PORT
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
MH_BIN=${MH_BIN:-$here/target/release/minimal-harness-gemini}
F=$here/crates/mh-provider-gemini/tests/fixtures
PORT=${PORT:-18799}
C=/tmp/cap
fail=0
for v in "${@:-cap4 cap5}"; do
  for v in $v; do
    rm -rf $C && mkdir -p $C/home/.gemini $C/ws && printf 'hello world\n' > $C/ws/hello.txt
    if [ "$v" = cap5 ]; then
      (cd $C/ws && git init -q)
      printf 'Global pref: use tabs.\n' > $C/home/.gemini/GEMINI.md
      printf '# Proj\nAlways run make test.\n' > $C/ws/GEMINI.md
      mkdir -p $C/ws/src && printf 'x\n' > $C/ws/src/a.rs
    fi
    python3 "$here/scripts/gemini_mock.py" $PORT "$F/script_red.json" $C/mock.jsonl & mp=$!
    sleep 1
    (cd $C/ws && "$MH_BIN" exec --base-url http://127.0.0.1:$PORT --api-key fake --model gemini-3.8-flash \
      --gemini-home $C/home/.gemini --workdir $C/ws --dump-requests $C/dump.jsonl \
      "Change world to gemini in hello.txt") > $C/out.jsonl || true
    kill $mp 2>/dev/null; wait $mp 2>/dev/null || true
    echo "== $v"
    python3 -I - "$F/gemini-cli-$v.jsonl" $C/dump.jsonl <<'PY' || fail=1
import json, re, sys
def norm(s):
    s = re.sub(r'_\d{13}_', '_TS_', s.replace('/private/tmp/cap', '/tmp/cap'))
    return re.sub(r"Today's date is [^(]*\(", "Today's date is DATE (", s)
a = [norm(json.dumps(json.loads(l), separators=(',', ':'), ensure_ascii=False)) for l in open(sys.argv[1])]
b = [norm(l.strip()) for l in open(sys.argv[2])]
ok = len(a) == len(b)
print('requests: gemini-cli %d, minimal-harness-gemini %d' % (len(a), len(b)))
for i, (x, y) in enumerate(zip(a, b)):
    if x == y:
        print('  request %d: identical (%d bytes)' % (i + 1, len(y))); continue
    ok = False
    k = next((j for j in range(min(len(x), len(y))) if x[j] != y[j]), min(len(x), len(y)))
    print('  request %d: DIFF at byte %d\n    want: %s\n    got:  %s' % (i + 1, k, x[max(0, k-120):k+200], y[max(0, k-120):k+200]))
sys.exit(0 if ok else 1)
PY
  done
done
exit $fail
