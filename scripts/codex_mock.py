#!/usr/bin/env python3
"""Scripted OpenAI Responses API mock. Logs every request to LOG (JSONL: method, path, headers, body)
and answers POST */responses with the next scripted reply as SSE.
usage: oai_mock.py PORT SCRIPT.json LOG.jsonl
SCRIPT.json: {"responses": [entry, ...]}  entry: [output_item, ...] or {"items": [...], "usage": {...}}
output items: message / function_call / custom_tool_call / reasoning
"""
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
DEF_USAGE = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 10, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 110}
PORT, SCRIPT, LOG = int(sys.argv[1]), sys.argv[2], sys.argv[3]
script = json.load(open(SCRIPT))
n = {"r": 0}
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_GET(self):
        self._log(b"")
        if self.path.rstrip("/").endswith("/models"):
            return self._send(200, "application/json", json.dumps({"object": "list", "data": [], "models": []}).encode())
        self._send(404, "application/json", b'{"error":{"message":"mock: unknown path"}}')
    def do_POST(self):
        ln = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(ln)
        self._log(raw)
        if not self.path.rstrip("/").endswith("/responses"):
            return self._send(404, "application/json", b'{"error":{"message":"mock: unknown path"}}')
        i = n["r"]; n["r"] += 1
        rs = script["responses"]
        e = rs[i] if i < len(rs) else [{"type": "message", "role": "assistant", "id": "msg_x", "content": [{"type": "output_text", "text": "(mock: script exhausted)", "annotations": []}]}]
        items, usage = (e["items"], e.get("usage", DEF_USAGE)) if isinstance(e, dict) else (e, DEF_USAGE)
        rid = "resp_%d" % (i + 1)
        evs = [{"type": "response.created", "response": {"id": rid, "status": "in_progress", "output": []}}]
        for k, it in enumerate(items):
            it = dict(it); it.setdefault("status", "completed")
            evs.append({"type": "response.output_item.added", "output_index": k, "item": it})
            if it["type"] == "message":
                t = it["content"][0]["text"]
                evs.append({"type": "response.output_text.delta", "item_id": it.get("id"), "output_index": k, "content_index": 0, "delta": t})
            evs.append({"type": "response.output_item.done", "output_index": k, "item": it})
        evs.append({"type": "response.completed", "response": {"id": rid, "status": "completed", "output": [dict(x, status="completed") for x in items], "usage": usage}})
        data = b"".join(b"event: " + e["type"].encode() + b"\ndata: " + json.dumps(e).encode() + b"\n\n" for e in evs)
        self._send(200, "text/event-stream", data)
    def _log(self, raw):
        with open(LOG, "a") as f:
            f.write(json.dumps({"method": self.command, "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": raw.decode("utf-8", "replace")}) + "\n")
    def _send(self, code, ctype, body):
        self.send_response(code); self.send_header("Content-Type", ctype); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
