#!/usr/bin/env python3
"""Computer use end to end: each harness binary built with the `cua` feature, on a scripted mock LLM,
with Cua Driver (the mock in crates/mh-cua/tests/mock-cua-driver by default, or a real one).

  cargo build -p minimal-harness-dsh -p minimal-harness-gemini -p minimal-harness-agy -p minimal-harness-codex \\
      --features minimal-harness-dsh/cua,minimal-harness-gemini/cua,minimal-harness-agy/cua,minimal-harness-codex/cua
  scripts/cua-demo.py [--driver auto|PATH] [--bin-dir target/debug] [--tool get_screen_size] [dsh gemini agy codex]

Per harness: `exec --cua-driver <driver>` on a mock whose first reply calls the driver's tool (dsh:
mcp__cua-driver-mcp__<tool>, gemini: mcp_cua-driver-mcp_<tool>, agy: call_mcp_tool, codex: an `exec`
cell awaiting tools.mcp__cua_driver_mcp__<tool>) and whose second reply ends the turn. Checks: the first
request declares the driver's tools (agy: lists the server in its system prompt; codex: the deferred
`mcp__cua_driver_mcp` namespace in its `<tools>` fragment), the driver got the call (mock: its call log), the second request carries the
tool's result. Exit status 0 when every check passed.
"""
import argparse, json, os, socket, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MOCK = os.path.join(here, "crates/mh-cua/tests/mock-cua-driver")
ap = argparse.ArgumentParser()
ap.add_argument("--driver", default=MOCK)
ap.add_argument("--bin-dir", default=os.path.join(here, "target/debug"))
ap.add_argument("--tool", default="get_screen_size", help="a read-only driver tool taking no arguments")
ap.add_argument("harness", nargs="*", default=["dsh", "gemini", "agy", "codex"])
a = ap.parse_args()
SERVER = "cua-driver-mcp"
fails = []


def check(ok, what):
    print(("  ok    " if ok else "  FAIL  ") + what)
    if not ok:
        fails.append(what)


class Mock(BaseHTTPRequestHandler):
    """Answers every POST with the next scripted reply; logs request bodies."""
    protocol_version = "HTTP/1.1"
    replies, bodies = [], []

    def log_message(self, *x):
        pass

    def do_GET(self):
        self._send(b'{"models":[]}', "application/json")

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if ":countTokens" in self.path:
            return self._send(b'{"totalTokens": 10}', "application/json")
        type(self).bodies.append(json.loads(raw or b"{}"))
        i = len(type(self).bodies) - 1
        r = type(self).replies
        self._send(r[min(i, len(r) - 1)], "text/event-stream")

    def _send(self, body, ctype):
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def sse_anthropic(blocks, stop):
    ev = [("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "deepseek-flash", "content": [], "stop_reason": None, "usage": {"input_tokens": 10, "output_tokens": 0}}})]
    for i, b in enumerate(blocks):
        if b["type"] == "tool_use":
            ev.append(("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}}))
            ev.append(("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(b["input"])}}))
        else:
            ev.append(("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}))
            ev.append(("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": b["text"]}}))
        ev.append(("content_block_stop", {"type": "content_block_stop", "index": i}))
    ev.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}))
    ev.append(("message_stop", {"type": "message_stop"}))
    return b"".join(("event: %s\ndata: %s\n\n" % (n, json.dumps(d))).encode() for n, d in ev)


def sse_gemini(parts):
    c = {"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5, "totalTokenCount": 15}}
    return b"data: " + json.dumps(c).encode() + b"\r\n\r\n"


def sse_responses(items):
    evs = [{"type": "response.created", "response": {"id": "resp_1", "status": "in_progress", "output": []}}]
    for k, it in enumerate(items):
        it = dict(it, status="completed")
        evs.append({"type": "response.output_item.added", "output_index": k, "item": it})
        evs.append({"type": "response.output_item.done", "output_index": k, "item": it})
    usage = {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 15}
    evs.append({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "output": items, "usage": usage}})
    return b"".join(("event: %s\ndata: %s\n\n" % (e["type"], json.dumps(e))).encode() for e in evs)


def serve(replies):
    h = type("H", (Mock,), {"replies": replies, "bodies": []})
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    srv = ThreadingHTTPServer(("127.0.0.1", port), h)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, h, "http://127.0.0.1:%d" % port


def run(harness):
    print("== %s" % harness)
    tmp = tempfile.mkdtemp(prefix="mh-cua-%s-" % harness)
    log = os.path.join(tmp, "driver-calls.jsonl")
    env = dict(os.environ, MOCK_CUA_LOG=log)
    if a.driver == MOCK:
        env["HOME"] = tmp  # a real driver finds its daemon through ~/Library/Caches: keep HOME then
    binp = os.path.join(a.bin_dir, "minimal-harness-" + harness)
    common = ["exec", "--cua-driver", a.driver, "--api-key", "x", "--workdir", tmp]
    if harness == "dsh":
        name = "mcp__%s__%s" % (SERVER, a.tool)
        srv, h, url = serve([sse_anthropic([{"type": "tool_use", "id": "toolu_1", "name": name, "input": {}}], "tool_use"), sse_anthropic([{"type": "text", "text": "done"}], "end_turn")])
        cmd = [binp] + common + ["--base-url", url]
    elif harness == "gemini":
        name = "mcp_%s_%s" % (SERVER, a.tool)
        srv, h, url = serve([sse_gemini([{"functionCall": {"name": name, "args": {}}}]), sse_gemini([{"text": "done"}])])
        cmd = [binp] + common + ["--base-url", url, "--gemini-home", os.path.join(tmp, ".gemini")]
    elif harness == "codex":
        name = "mcp__%s__%s" % (SERVER.replace("-", "_"), a.tool)
        js = "const r = await tools.%s({});\ntext(JSON.stringify(r));\n" % name
        msg = {"type": "message", "role": "assistant", "id": "msg_2", "content": [{"type": "output_text", "text": "done", "annotations": []}]}
        srv, h, url = serve([sse_responses([{"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "exec", "input": js}]), sse_responses([msg])])
        cmd = [binp] + common + ["--base-url", url + "/v1", "--codex-home", os.path.join(tmp, "codex")]
    else:
        name = "call_mcp_tool"
        args = {"ServerName": SERVER, "ToolName": a.tool, "Arguments": "{}"}
        srv, h, url = serve([sse_gemini([{"functionCall": {"name": name, "args": args}}]), sse_gemini([{"text": "done"}])])
        cmd = [binp] + common + ["--base-url", url, "--app-data-dir", os.path.join(tmp, "app"), "--skills-dir", os.path.join(tmp, "skills")]
    p = subprocess.run(cmd + ["What is the screen size?"], env=env, capture_output=True, text=True, timeout=120)
    srv.shutdown()
    events = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
    check(p.returncode == 0, "exec exited 0 (rc=%d; stderr tail: %s)" % (p.returncode, p.stderr.strip().splitlines()[-1:] if p.stderr.strip() else ""))
    for l in p.stderr.splitlines():
        if "cua-driver" in l:
            print("        stderr: " + l)
    b = h.bodies
    check(len(b) == 2, "two model requests (got %d)" % len(b))
    if not b:
        return
    first = json.dumps(b[0])
    if harness == "dsh":
        names = [t["name"] for t in b[0].get("tools", [])]
        cua = [n for n in names if n.startswith("mcp__%s__" % SERVER)]
    elif harness == "gemini":
        names = [d["name"] for t in b[0].get("tools", []) for d in t.get("functionDeclarations", [])]
        cua = [n for n in names if n.startswith("mcp_%s_" % SERVER)]
    elif harness == "codex":
        # MCP tools are deferred: not in the `additional_tools` item (exec, wait, ...), a `<tools>`
        # namespace line in the permissions developer message, reached from `exec` (ALL_TOOLS lists
        # their declarations).
        names = [t["name"] for it in b[0].get("input", []) if it.get("type") == "additional_tools" for ns in it.get("tools", []) for t in ns.get("tools", [])]
        frag = [c["text"] for it in b[0].get("input", []) if it.get("role") == "developer" for c in it.get("content", []) if c.get("text", "").startswith("<tools>")]
        ns = name.rsplit("__", 1)[0]
        check(any(("- " + ns) in f for f in frag), "the <tools> fragment lists the deferred namespace %s" % ns)
        check("exec" in names, "tool list has exec (%s); the driver's tools are reached from it" % ", ".join(n or "?" for n in names))
    else:
        names = [d["name"] for t in b[0].get("tools", []) for d in t.get("functionDeclarations", [])]
        sysp = json.dumps(b[0].get("systemInstruction", {}))
        cua = [n for n in names if n == "call_mcp_tool"]
        check("# %s" % SERVER in sysp and a.tool in sysp, "system prompt lists server %s with %s" % (SERVER, a.tool))
    if harness != "codex":
        check(name in names, "tool list has %s (%d driver tools of %d: %s ...)" % (name, len(cua), len(names), ", ".join(cua[:4])))
    if a.driver == MOCK:
        calls = [json.loads(l) for l in open(log)] if os.path.exists(log) else []
        check([c.get("name") for c in calls] == [a.tool], "the driver got the call: %s" % calls)
    second = json.dumps(b[1]) if len(b) > 1 else ""
    res = [e for e in events if e.get("type") == "item.completed" and "mcp" in json.dumps(e)]
    if a.driver == MOCK:
        check("1512" in second, "the second request carries the result (width 1512)")
    else:
        check(len(second) > len(first), "the second request carries a result")
    for e in res[:1]:
        print("        event: " + json.dumps(e)[:300])


for hs in a.harness:
    run(hs)
print("FAILED: %d" % len(fails) if fails else "all checks passed")
sys.exit(1 if fails else 0)
