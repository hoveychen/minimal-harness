#!/usr/bin/env python3
"""Scripted Gemini API mock. Logs every request (raw body) to LOG as JSONL and answers
streamGenerateContent with the next scripted reply (a list of chunk objects) as SSE.

usage: gemini_mock.py PORT SCRIPT.json LOG.jsonl
SCRIPT.json: {"stream": [reply, ...], "generate": [resp, ...], "sub": [reply, ...]}
  reply: [chunk, ...] or {"delay_ms": N, "chunks": [chunk, ...]} (answered after N ms)
  "sub" (optional): the replies for requests whose system instruction starts with agy's
  `<Agent System Instructions>` (an agy-like subagent); without it they share "stream".
In a reply, `<CONV_ID>` / `<SUB_ID>` become the `Conversation ID:` of the last main / sub
request received, `<APP_DATA_DIR>` its `App Data Directory:` (agy-like requests only).
"""
import json, re, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT, SCRIPT, LOG = int(sys.argv[1]), sys.argv[2], sys.argv[3]
script = json.load(open(SCRIPT))
counters = {"stream": 0, "generate": 0, "sub": 0}
learned = {}
lock = threading.Lock()


def learn(raw, key):
    try:
        si = json.loads(raw)["systemInstruction"]["parts"][0]["text"]
    except Exception:
        return
    m = re.search(r"Conversation ID: (\S+)", si)
    if m:
        learned[key] = m.group(1)
    m = re.search(r"App Data Directory: (\S+)", si)
    if m:
        learned["<APP_DATA_DIR>"] = m.group(1)


def fill(s):
    for k, v in learned.items():
        s = s.replace(k, v)
    return s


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
            sub = "sub" in script and b'"text":"<Agent System Instructions>' in raw.replace(b'": "', b'":"')
            key = "sub" if sub else "stream"
            with lock:
                learn(raw, "<SUB_ID>" if sub else "<CONV_ID>")
                i = counters[key]
                counters[key] += 1
                replies = script[key]
                reply = replies[i] if i < len(replies) else [
                    {"candidates": [{"content": {"role": "model", "parts": [{"text": "(mock: script exhausted)"}]}, "finishReason": "STOP"}]}]
                if isinstance(reply, dict):
                    delay, chunks = reply.get("delay_ms", 0), reply["chunks"]
                else:
                    delay, chunks = 0, reply
                data = b"".join(b"data: " + fill(json.dumps(c)).encode() + b"\r\n\r\n" for c in chunks)
            if delay:
                time.sleep(delay / 1000)
            return self._send(200, "text/event-stream", data)
        if ":generateContent" in p:
            with lock:
                i = counters["generate"]
                counters["generate"] += 1
            gen = script.get("generate", [])
            resp = gen[i] if i < len(gen) else {"candidates": [{"content": {"role": "model", "parts": [{"text": "{}"}]}, "finishReason": "STOP"}]}
            return self._send(200, "application/json", json.dumps(resp).encode())
        self._send(404, "application/json", b'{"error":{"code":404,"message":"mock: unknown path"}}')

    def _log(self, raw):
        with lock, open(LOG, "a") as f:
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
