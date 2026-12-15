#!/usr/bin/env bash
# Request comparison against agy 1.5.12 (Antigravity CLI): replays the captured SSE replies
# (crates/mh-harness-agy/ref/agy-capture) from a mock Gemini server, runs minimal-harness-agy in a
# fresh workspace, and compares every request body with the captured one after normalization
# (paths, conversation id, timestamps, OS/shell). The intentional differences are applied to the
# capture side and printed; anything else fails the run. A second pass with
# --function-response-role model must match agy's functionResponse form too.
#
#   scripts/compare-agy.sh [edit|tools|compact|files|files2|bg|sub|ask|compact2 ...]   env: MH_BIN
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
MH_BIN=${MH_BIN:-$here/target/release/minimal-harness-agy}
[ -x "$MH_BIN" ] || (cd "$here" && cargo build --release -p minimal-harness-agy)
echo "== function responses as role user (default)"
python3 -I "$here/scripts/compare_agy.py" "$MH_BIN" "$@"
echo "== --function-response-role model (agy's form)"
python3 -I "$here/scripts/compare_agy.py" "$MH_BIN" "$@" --fr-model
