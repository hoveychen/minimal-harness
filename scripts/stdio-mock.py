#!/usr/bin/env python3
"""Drive `minimal-harness-dsh stdio` through dongle-agent's mock LLM (acceptance for the stdio protocol).

  scripts/stdio-mock.py [--bin PATH] [--dongle DIR] [--out DIR]

1. exec on dongle's ref/compare/mock_script.json (the compare-dongle.sh run) -> reference bodies;
2. stdio, same script + a few more turns, same workspace path:
   turn 1 = the exec prompt (streamed item.delta events, the edit lands), its request bodies must equal
   the exec ones byte for byte; turn 2 = a follow-up with a file attachment (continues the
   conversation); turn 3 runs `sleep 30` and is interrupted (turn/interrupt) -> turn.failed; turn 4
   continues after the interruption; plan/set on/off, session/state, session/history;
3. resume: a new process, session/start with the exported history; its first request extends the old
   conversation; a goal round opened by goal/set create, then paused.
Exit status 0 when every check passed.
"""
import argparse, base64, glob, json, os, queue, shutil, socket, subprocess, sys, tempfile, threading, time

here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ap = argparse.ArgumentParser()
ap.add_argument("--bin", default=os.environ.get("MH_BIN", os.path.join(here, "target/debug/minimal-harness-dsh")))
ap.add_argument("--dongle", default=os.environ.get("DONGLE_DIR", os.path.expanduser("~/workspace/agent-dongle/agent")))
ap.add_argument("--out", default=None)
a = ap.parse_args()
OUT = a.out or tempfile.mkdtemp(prefix="mh-stdio-")
os.makedirs(OUT, exist_ok=True)
PROMPT = "Fix the typo in notes.txt: change 'line two' to 'line 2'."
BASE = json.load(open(os.path.join(a.dongle, "ref/compare/mock_script.json")))
fails = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def workspace(d):
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(os.path.join(d, "src"))
    open(os.path.join(d, "notes.txt"), "w").write("hello world\nline two\n")
    open(os.path.join(d, "src/main.rs"), "w").write('fn main() {\n    println!("hi");\n}\n')
    return os.path.realpath(d)


class Mock:
    def __init__(self, name, script):
        self.dir = os.path.join(OUT, name)
        shutil.rmtree(self.dir, ignore_errors=True)
        sp = os.path.join(OUT, name + ".script.json")
        json.dump(script, open(sp, "w"))
        self.port = free_port()
        self.p = subprocess.Popen([sys.executable, os.path.join(a.dongle, "tools/mock_llm.py"), "--port", str(self.port), "--out", self.dir, "--script", sp], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", self.port), 0.2).close()
                break
            except OSError:
                time.sleep(0.05)

    def bodies(self):
        out = []
        for f in sorted(glob.glob(self.dir + "/req*.json")):
            j = json.load(open(f))
            if j["body"].get("tools"):
                out.append(j["body"])
        return out

    def stop(self):
        self.p.kill()
        self.p.wait()


def env():
    e = dict(os.environ)
    for k in ("DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL", "MH_BASE_URL", "MH_API_KEY"):
        e.pop(k, None)
    return e


class Client:
    def __init__(self, port, ws):
        self.p = subprocess.Popen([a.bin, "stdio", "--base-url", f"http://127.0.0.1:{port}", "--api-key", "sk-fake", "--workdir", ws], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(os.path.join(OUT, "stdio.stderr"), "a"), text=True, env=env())
        self.q = queue.Queue()
        self.replies = {}
        self.events = []
        self.cv = threading.Condition()
        self.n = 0
        self.log = open(os.path.join(OUT, "stdio.jsonl"), "a")
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.p.stdout:
            self.log.write(line)
            self.log.flush()
            m = json.loads(line)
            with self.cv:
                if "id" in m and "method" not in m:
                    self.replies[m["id"]] = m
                elif m.get("method") == "event":
                    self.events.append(m["params"])
                self.cv.notify_all()

    def call(self, method, **params):
        self.n += 1
        i = self.n
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        with self.cv:
            self.cv.wait_for(lambda: i in self.replies, 30)
            return self.replies.pop(i)

    def wait(self, pred, timeout=60):
        """Wait for the first event (from the current mark on) that matches; returns it."""
        end = time.time() + timeout
        with self.cv:
            while True:
                for e in self.events[self.mark:]:
                    if pred(e):
                        return e
                left = end - time.time()
                if left <= 0:
                    return None
                self.cv.wait(left)

    def since(self):
        with self.cv:
            return list(self.events[self.mark:])

    def set_mark(self):
        with self.cv:
            self.mark = len(self.events)

    def close(self):
        self.p.stdin.close()
        self.p.wait(10)


done = lambda e: e.get("type") in ("turn.completed", "turn.failed")

# 1. exec reference
ws = os.path.join(OUT, "ws")
m = Mock("exec", BASE)
WS = workspace(ws)
r = subprocess.run([a.bin, "exec", "--base-url", f"http://127.0.0.1:{m.port}", "--api-key", "sk-fake", "--workdir", WS, PROMPT], capture_output=True, text=True, env=env())
m.stop()
ref = m.bodies()
check(r.returncode == 0 and len(ref) == len(BASE), f"exec reference run: {len(ref)} agent requests")
exec_events = [json.loads(l) for l in r.stdout.splitlines()]

# 2. stdio
extra = [
    {"text": "Second answer."},
    {"tool_calls": [{"name": "bash", "arguments": {"description": "Wait", "command": "sleep 30"}}]},
    {"text": "Resumed after the interruption."},
    {"text": "Answer after resume."},
]
m = Mock("stdio", BASE + extra)
WS = workspace(ws)
c = Client(m.port, WS)
init = c.call("initialize")
check(init.get("result", {}).get("protocol") == "mh-stdio/1", "initialize")
st = c.call("session/start")  # no title here: the mock numbers thinking blocks by request, titles included
sid = st["result"]["session_id"]
check(st["result"].get("harness") == "dsh" and st["result"].get("workdir") == WS, "session/start: " + json.dumps(st["result"]))

c.set_mark()
t1 = c.call("turn/start", session_id=sid, text=PROMPT)
check(t1.get("result", {}).get("turn") == 1, "turn/start #1 accepted")
busy = c.call("turn/start", session_id=sid, text="again")
check(busy.get("error", {}).get("code") == -32001, "a second turn/start while busy -> -32001")
e = c.wait(done)
check(e and e["type"] == "turn.completed" and e.get("settled") is True and e["usage"]["input_tokens"] > 0, "turn 1 completed: " + json.dumps(e))
evs = c.since()
types = [x["type"] for x in evs]
check([t for t in types if t != "state"][0] == "turn.started" and all(x.get("session_id") == sid for x in evs), "events carry session_id, start with turn.started")
check("item.delta" in types and "item.started" in types and "usage" in types and "item.updated" in types, "streamed item.delta / tool items / todo_list / usage")
# the same event mapping as exec: compare the type sequence of the turn
ex = [x["type"] for x in exec_events if x["type"] not in ("session.started", "turn.started", "turn.completed")]
ours = [x["type"] for x in evs if x["type"] not in ("turn.started", "turn.completed", "state", "title")]
check(ex == ours, f"same event sequence as exec ({len(ex)} events)")
check(open(os.path.join(WS, "notes.txt")).read() == "hello world\nline 2\n", "the edit landed")
bodies = m.bodies()
same = len(bodies) >= len(ref) and all(json.dumps(x, sort_keys=False) == json.dumps(y, sort_keys=False) for x, y in zip(ref, bodies))
if not same:
    for i, (x, y) in enumerate(zip(ref, bodies)):
        if x != y:
            sx, sy = json.dumps(x), json.dumps(y)
            k = next((k for k in range(min(len(sx), len(sy))) if sx[k] != sy[k]), min(len(sx), len(sy)))
            print(f"  body {i+1} differs at {k}: {sx[k-60:k+60]!r} | {sy[k-60:k+60]!r}")
            break
check(same, f"turn 1 request bodies identical to exec ({len(ref)} requests)")

# turn 2: follow-up with a file attachment
c.set_mark()
att = {"type": "file", "name": "extra.txt", "data": base64.b64encode(b"attached content\n").decode()}
c.call("turn/start", session_id=sid, text="And now?", attachments=[att])
e = c.wait(done)
msg = [x for x in c.since() if x["type"] == "item.completed" and x["item"]["type"] == "agent_message"]
check(e and e["type"] == "turn.completed" and msg and msg[-1]["item"]["text"].strip() == "Second answer.", "turn 2 (continued) answered")
b = m.bodies()[-1]
last_user = [x for x in b["messages"] if x["role"] == "user"][-1]
texts = [p.get("text", "") for p in last_user["content"]] if isinstance(last_user["content"], list) else [last_user["content"]]
check(any("extra.txt" in t for t in texts) and texts[-1] == "And now?" and len(b["messages"]) > len(ref[-1]["messages"]), "turn 2 request: attachment handle, then text, after turn 1's messages")

# turn 3: interrupted while `sleep 30` runs
c.set_mark()
c.call("turn/start", session_id=sid, text="Wait a bit.")
started = c.wait(lambda e: e.get("type") == "item.started" and e["item"]["name"] == "bash", 20)
check(started is not None, "turn 3: bash started")
t0 = time.time()
c.call("turn/interrupt", session_id=sid)
e = c.wait(done, 20)
check(e and e["type"] == "turn.failed" and time.time() - t0 < 10, "turn 3 interrupted -> turn.failed: " + json.dumps(e and e.get("error")))
c.set_mark()
c.call("turn/start", session_id=sid, text="Go on.")
e = c.wait(done)
msg = [x for x in c.since() if x["type"] == "item.completed" and x["item"]["type"] == "agent_message"]
check(e and e["type"] == "turn.completed" and msg and msg[-1]["item"]["text"].strip() == "Resumed after the interruption.", "turn 4 continues after the interruption")

# plan mode and state
r = c.call("plan/set", session_id=sid, active=True)
s = c.call("session/state", session_id=sid)["result"]
check(r.get("result", {}).get("text") and s["plan"] is True and s["busy"] is False and s["usage"]["output_tokens"] > 0, "plan/set on -> state.plan")
c.call("plan/set", session_id=sid, active=False)
check(c.call("session/state", session_id=sid)["result"]["plan"] is False, "plan/set off")
check(c.call("plan/review", session_id=sid, decision="approve")["result"]["ok"] is False, "plan/review with no open review -> ok:false")
check(c.call("agent/interrupt", session_id=sid, agent_id="nope").get("error", {}).get("code") == -32003, "agent/interrupt unknown -> -32003")
check(c.call("nope/nope").get("error", {}).get("code") == -32601, "unknown method -> -32601")
h = c.call("session/history", session_id=sid)["result"]
check(len(h["history"]) >= 10 and h["cwd"] == WS, f"session/history: {len(h['history'])} messages")
n_before = len(m.bodies())
c.close()

# 3. resume in a new process, then a goal round
c = Client(m.port, WS)
st = c.call("session/start", history=h["history"], session_id=sid, cwd=h["cwd"], title=True)
check(st.get("result", {}).get("session_id") == sid, "resume: session/start with history")
c.set_mark()
c.call("turn/start", text="After resume?")  # single session: session_id may be left out
e = c.wait(done)
b = m.bodies()[n_before]
prev = m.bodies()[n_before - 1]
check(e and e["type"] == "turn.completed" and b["messages"][: len(prev["messages"]) - 1] == prev["messages"][: len(prev["messages"]) - 1], "resumed request extends the old conversation")
check(c.wait(lambda e: e.get("type") == "title", 10) is not None, "title event (session/start title: true)")
c.set_mark()
g = c.call("goal/set", action="create", objective="Make the notes tidy")
check(g.get("result", {}).get("goal", {}).get("objective") == "Make the notes tidy", "goal/set create")
e = c.wait(lambda e: e.get("type") == "turn.started", 20)
check(e and e.get("reason") == "goal", "goal round opened a turn by itself (reason goal)")
c.wait(lambda e: e.get("type") == "goal_round", 20)
c.call("goal/set", action="pause")
c.wait(done, 30)
c.call("goal/set", action="clear")
check(c.call("session/state")["result"]["goal"] is None, "goal cleared")
c.call("shutdown")
c.p.wait(10)
check(c.p.returncode == 0, "shutdown -> exit 0")
m.stop()
print(f"\n{len(fails)} failed; transcript: {OUT}/stdio.jsonl")
sys.exit(1 if fails else 0)
