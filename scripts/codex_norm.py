"""Normalize Responses request bodies for scripts/compare-codex.sh (and fixture extraction):
drop client_metadata (codex telemetry, not sent by us), workspace path -> <WS>, date/timezone,
uuids, unified-exec Chunk ID and Wall time (classic `Wall time: x` and code mode `Wall time x`).  usage: codex_norm.py WS_PATH... < bodies.jsonl"""
import json, re, sys
ws = sorted(sys.argv[1:], key=len, reverse=True)
def norm(body):
    b = json.loads(body) if isinstance(body, str) else body
    b.pop('client_metadata', None)
    s = json.dumps(b, separators=(',', ':'), ensure_ascii=False)
    for w in ws:
        s = s.replace(w, '<WS>')
    s = re.sub(r'<current_date>[^<]*</current_date>', '<current_date>DATE</current_date>', s)
    s = re.sub(r'<timezone>[^<]*</timezone>', '<timezone>TZ</timezone>', s)
    s = re.sub(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', 'UUID', s)
    s = re.sub(r'Chunk ID: [0-9a-f]{6}', 'Chunk ID: CHUNK', s)
    s = re.sub(r'Wall time: [0-9.]+ seconds', 'Wall time: WALL seconds', s)
    s = re.sub(r'Wall time [0-9.]+ seconds', 'Wall time WALL seconds', s)  # code mode exec/wait
    return s
if __name__ == '__main__':
    for l in sys.stdin:
        if l.strip():
            print(norm(l))
