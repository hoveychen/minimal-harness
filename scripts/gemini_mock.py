#!/usr/bin/env python3
"""Scripted Gemini API mock. Logs every request (raw body) to LOG as JSONL and answers
streamGenerateContent with the next scripted reply (a list of chunk objects) as SSE.

usage: gemini_mock.py PORT SCRIPT.json LOG.jsonl
SCRIPT.json: {"stream": [[chunk, chunk...], ...], "generate": [resp, ...]}
"""
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT, SCRIPT, LOG = int(sys.argv[1]), sys.argv[2], sys.argv[3]
script = json.load(open(SCRIPT))
counters = {"stream": 0, "generate": 0}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        self._log(b"")
        body = json.dumps({"models": [{"name": "models/gemini-4-neon"}]}).encode()
        self._send(200, "application/json", body)

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n)
        self._log(raw)
        p = self.path
        if ":countTokens" in p:
            return self._send(200, "application/json", b'{"totalTokens": 10}')
        if ":streamGenerateContent" in p:
            i = counters["stream"]
            counters["stream"] += 1
            chunks = script["stream"][i] if i < len(script["stream"]) else [
                {"candidates": [{"content": {"role": "model", "parts": [{"text": "(mock: script exhausted)"}]}, "finishReason": "STOP"}]}]
            data = b"".join(b"data: " + json.dumps(c).encode() + b"\r\n\r\n" for c in chunks)
            return self._send(200, "text/event-stream", data)
        if ":generateContent" in p:
            i = counters["generate"]
            counters["generate"] += 1
            gen = script.get("generate", [])
            resp = gen[i] if i < len(gen) else {"candidates": [{"content": {"role": "model", "parts": [{"text": "{}"}]}, "finishReason": "STOP"}]}
            return self._send(200, "application/json", json.dumps(resp).encode())
        self._send(404, "application/json", b'{"error":{"code":404,"message":"mock: unknown path"}}')

    def _log(self, raw):
        with open(LOG, "a") as f:
            f.write(json.dumps({"method": self.command, "path": self.path,
                                "headers": {k.lower(): v for k, v in self.headers.items()},
                                "body": raw.decode("utf-8", "replace")}) + "\n")

    def _send(self, code, ctype, body):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
