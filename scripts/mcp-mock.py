#!/usr/bin/env python3
"""Drive `minimal-harness-dsh mcp` as an MCP client would, against dongle-agent's mock LLM.

  scripts/mcp-mock.py [--bin PATH] [--dongle DIR] [--out DIR]

- initialize (protocol version negotiation), tools/list;
- tools/call run on a task that delegates to two subagents (the dsh-capture-p2 `sub` script): the call
  returns only once both have settled and the parent has answered; progress notifications arrive for
  the progressToken, subagent steps included;
- tools/call reply continues the session;
- a run that is cancelled (notifications/cancelled) while `sleep 30` runs: no response, and the session
  can be continued with reply.
Exit status 0 when every check passed.
"""
import argparse, json, os, queue, shutil, socket, subprocess, sys, tempfile, threading, time

here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ap = argparse.ArgumentParser()
ap.add_argument("--bin", default=os.environ.get("MH_BIN", os.path.join(here, "target/debug/minimal-harness-dsh")))
ap.add_argument("--dongle", default=os.environ.get("DONGLE_DIR", os.path.expanduser("~/workspace/agent-dongle/agent")))
ap.add_argument("--out", default=None)
a = ap.parse_args()
OUT = a.out or tempfile.mkdtemp(prefix="mh-mcp-")
os.makedirs(OUT, exist_ok=True)
fails = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)


script = json.load(open(os.path.join(here, "crates/mh-harness-dsh/ref/dsh-capture-p2/sub/script.json")))
script["conversations"].append({"match": "SLOW-TASK", "turns": [{"tool_calls": [{"name": "bash", "arguments": {"description": "Wait", "command": "sleep 30"}}]}, {"text": "Picked up after the cancel."}]})
sp = os.path.join(OUT, "script.json")
json.dump(script, open(sp, "w"))
ws = os.path.join(OUT, "ws")
shutil.rmtree(ws, ignore_errors=True)
os.makedirs(ws)
open(os.path.join(ws, "a.txt"), "w").write("alpha\nbeta\n")
open(os.path.join(ws, "b.txt"), "w").write("hello\n")
s = socket.socket()
s.bind(("127.0.0.1", 0))
port = s.getsockname()[1]
s.close()
mock = subprocess.Popen([sys.executable, os.path.join(a.dongle, "tools/mock_llm.py"), "--port", str(port), "--out", os.path.join(OUT, "reqs"), "--script", sp], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for _ in range(100):
    try:
        socket.create_connection(("127.0.0.1", port), 0.2).close()
        break
    except OSError:
        time.sleep(0.05)
env = {k: v for k, v in os.environ.items() if k not in ("DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL")}
p = subprocess.Popen([a.bin, "mcp", "--base-url", f"http://127.0.0.1:{port}", "--api-key", "sk-fake", "--workdir", os.path.realpath(ws)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(os.path.join(OUT, "mcp.stderr"), "w"), text=True, env=env)
msgs = queue.Queue()
log = open(os.path.join(OUT, "mcp.jsonl"), "w")


def reader():
    for line in p.stdout:
        log.write(line)
        log.flush()
        msgs.put(json.loads(line))


threading.Thread(target=reader, daemon=True).start()
nid = [0]
progress = []


def send(m):
    p.stdin.write(json.dumps(m) + "\n")
    p.stdin.flush()


def request(method, params, wait=True, timeout=60):
    nid[0] += 1
    i = nid[0]
    send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
    return wait_for(i, timeout) if wait else i


def wait_for(i, timeout=60):
    end = time.time() + timeout
    while time.time() < end:
        try:
            m = msgs.get(timeout=max(0.01, end - time.time()))
        except queue.Empty:
            break
        if m.get("method") == "notifications/progress":
            progress.append(m["params"])
        elif m.get("id") == i:
            return m
    return None


r = request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mcp-mock", "version": "0"}})
check(r["result"]["protocolVersion"] == "2025-06-18" and "tools" in r["result"]["capabilities"], "initialize: " + json.dumps(r["result"]["serverInfo"]))
send({"jsonrpc": "2.0", "method": "notifications/initialized"})
r = request("initialize", {"protocolVersion": "1999-01-01", "capabilities": {}, "clientInfo": {"name": "x", "version": "0"}})
check(r["result"]["protocolVersion"] == "2025-11-25", "unknown protocol version -> our newest")
M = {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}, "io.modelcontextprotocol/clientInfo": {"name": "mcp-mock", "version": "0"}}
r = request("server/discover", {"_meta": M})
check(r["result"]["supportedVersions"] == ["2026-07-28"] and r["result"]["resultType"] == "complete" and "io.modelcontextprotocol/serverInfo" in r["result"]["_meta"], "server/discover (2026-07-28)")
r = request("tools/list", {"_meta": dict(M, **{"io.modelcontextprotocol/protocolVersion": "1900-01-01"})})
check(r["error"]["code"] == -32022 and r["error"]["data"]["requested"] == "1900-01-01", "unsupported _meta version -> -32022")
r = request("tools/list", {"_meta": M})
check(r["result"]["resultType"] == "complete" and len(r["result"]["tools"]) == 2, "stateless tools/list carries resultType")
r = request("tools/list", {})
names = [t["name"] for t in r["result"]["tools"]]
check(names == ["run", "reply"] and r["result"]["tools"][0]["inputSchema"]["required"] == ["prompt"], f"tools/list: {names}")

t0 = time.time()
r = request("tools/call", {"name": "run", "arguments": {"prompt": "PARENT-TASK: ask two subagents about a.txt and b.txt."}, "_meta": {"progressToken": "tok-1"}}, timeout=120)
res = r["result"]
text = res["content"][0]["text"].strip()
sid = res["structuredContent"]["session_id"]
check(not res["isError"] and text == "Both done: alpha and hello.", f"run waited for both subagents: {text!r} ({time.time()-t0:.1f}s)")
check(any(c["text"].startswith("session_id: " + sid) for c in res["content"]), "session_id in the text content too")
mine = [x for x in progress if x["progressToken"] == "tok-1"]
check(len(mine) >= 5 and [x["progress"] for x in mine] == sorted(set(x["progress"] for x in mine)), f"{len(mine)} increasing progress notifications")
check(any("subagent started" in x["message"] for x in mine) and any(x["message"].startswith("[") for x in mine), "progress includes subagent steps")

r = request("tools/call", {"name": "reply", "arguments": {"session_id": sid, "prompt": "PARENT-TASK: anything else?"}, "_meta": M})
check(r["result"].get("resultType") == "complete", "stateless tools/call carries resultType")
check(r["result"]["content"][0]["text"].strip() == "final." and not r["result"]["isError"], "reply continues the session")
r = request("tools/call", {"name": "reply", "arguments": {"session_id": "nope", "prompt": "x"}})
check(r["result"]["isError"], "reply to an unknown session -> isError")

i = request("tools/call", {"name": "run", "arguments": {"prompt": "SLOW-TASK: wait."}, "_meta": {"progressToken": "tok-2"}}, wait=False)
end = time.time() + 20
while time.time() < end and not any(x["progressToken"] == "tok-2" and x["message"].startswith("bash") for x in progress):
    m = wait_for(-1, 0.2)
check(any(x["progressToken"] == "tok-2" and x["message"].startswith("bash") for x in progress), "slow run: bash started")
t0 = time.time()
send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": i, "reason": "test"}})
check(wait_for(i, 5) is None, "cancelled call gets no response")
sid2 = next((x["message"].split()[1] for x in progress if x["progressToken"] == "tok-2" and x["message"].startswith("session_id: ")), None)
r = request("tools/call", {"name": "reply", "arguments": {"session_id": sid2, "prompt": "SLOW-TASK: go on."}})
check(sid2 and r["result"]["content"][0]["text"].strip() == "Picked up after the cancel.", "the cancelled session goes on with reply: " + r["result"]["content"][0]["text"].strip())
r = request("ping", {})
check(r.get("result") == {}, "ping")
p.stdin.close()
p.wait(10)
check(p.returncode == 0, "stdin closed -> exit 0")
mock.kill()
print(f"\n{len(fails)} failed; transcript: {OUT}/mcp.jsonl")
sys.exit(1 if fails else 0)
