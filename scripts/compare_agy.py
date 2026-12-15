#!/usr/bin/env python3
"""Request comparison against agy 1.5.12 (see scripts/compare-agy.sh).

Replays the captured SSE replies (crates/mh-harness-agy/ref/agy-capture/*.replies.json) from
scripts/gemini_mock.py, runs `minimal-harness-agy exec` against it in a fresh workspace, and
compares every request body the mock received with the captured inner request, after
normalization. The intentional differences are applied to the capture side and printed.

usage: compare_agy.py BIN [edit|tools|compact|files|files2|bg|sub|ask|compact2 ...] [--fr-model]

The later scenarios (files, files2, bg, sub, ask, compact2) take their prompt from the capture.
`sub` compares the root's requests and the subagent's (agy's `<Agent System Instructions>`
prompt) as two streams; `bg` and `sub` delay some replies so background notifications and
subagent messages arrive where they did in the capture.
"""
import json, os, re, shutil, socket, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CAP = os.path.join(HERE, "crates/mh-harness-agy/ref/agy-capture")
CUT_TOOLS = {"schedule", "search_web", "run_workflow", "swarm"}
BUILTIN_SKILLS = re.compile(r"- (agy-customizations|antigravity-guide|run-workflow|swarm|swarm_monitor|swarm_pane) \(<APP_DATA_DIR>/builtin/[^\n]*\n")
PROMPTS = {
    "edit": "Change world to gemini in hello.txt",
    "compact": "Change world to gemini in hello.txt ;; /compact",
    "compact2": "Do these steps one at a time, in order, one tool call per step: 1) change world to gemini in hello.txt. 2) run the command `sleep 300` with WaitMsBeforeAsync 500 and IsDaemon true. Then reply with just: started ;; /compact ;; Reply with just: ok",
    "tools": "Do these steps one at a time, in order, one tool call per step: 1) read the file missing.txt in this folder (it does not exist). 2) run the command: echo hi 3) create new.txt in this folder containing abc 4) in hello.txt replace the text nothere with x (this is expected to fail). Then reply with just: done",
}

args = [a for a in sys.argv[1:] if not a.startswith("--")]
FR_MODEL = "--fr-model" in sys.argv
BIN, RUNS = os.path.abspath(args[0]), args[1:] or ["edit", "tools", "compact", "files", "files2", "bg", "sub", "ask", "compact2"]
# reply index -> ms to hold it back (the capture's timing): bg's manage_task status runs once
# `sleep 8` has finished; the echoer answers after the root's manage_subagents list
DELAYS = {"bg": {"stream": {2: 9000}}, "sub": {"sub": {0: 1500, 1: 1000}}}
notes = {}


def note(run, what):
    notes.setdefault(run, [])
    if what not in notes[run]:
        notes[run].append(what)


def must_replace(s, old, new):
    assert s.count(old) == 1, (old[:60], s.count(old))
    return s.replace(old, new)


def section_cut(s, tag):
    a = s.index("<%s>" % tag)
    b = s.index("</%s>" % tag) + len("</%s>" % tag) + 1
    return s[:a] + s[b:]


def agy_sub_system(run, s):
    """A subagent's prompt carries the root's <messaging> section: the same cut."""
    s = must_replace(s, "from: agents, background tasks, user-queued messages.", "from: agents, background tasks.")
    s = must_replace(s, "- A **user-queued message** is ready to be dequeued\n", "")
    note(run, "subagent prompt: cut user-queued messaging (as in the root prompt)")
    return s


def agy_system(run, s):
    """The cuts ref/gen.py makes to the upstream prompt (UPSTREAM.md), on the rendered capture."""
    s = section_cut(s, "conversation_transcript")
    a = s.index("Available slash commands you can recommend to the user:\n")
    b = s.index("</slash_commands>")
    s = s[:a] + "\n".join(l for l in s[a:b].split("\n") if not l.startswith("- /") or l.startswith("- /compact:")) + s[b:]
    s = must_replace(s, "(e.g., typing `/goal` or `/schedule`)", "(e.g., typing `/compact`)")
    s = must_replace(s, '(e.g., "You can use the `/goal` command to...")', '(e.g., "You can use the `/compact` command to...")')
    s = must_replace(s, "from: agents, background tasks, user-queued messages.", "from: agents, background tasks.")
    s = must_replace(s, "- A **user-queued message** is ready to be dequeued\n", "")
    s = re.sub(r"- research: [^\n]*\n", "", s)
    s = re.sub(r"- image-generator: [^\n]*\n", "", s)
    n = len(BUILTIN_SKILLS.findall(s))
    s = BUILTIN_SKILLS.sub("", s)
    note(run, "system prompt: cut <conversation_transcript>, slash commands other than /compact, user-queued messaging, research/image-generator subagents, %d agy built-in skills" % n)
    return s


def capture_side(run, req):
    r = dict(req["request"])
    r.pop("labels", None)
    r.pop("sessionId", None)
    note(run, "dropped the Cloud Code envelope (project, requestId, model, userAgent, requestType) and request.labels / request.sessionId")
    r["tools"] = [t for t in r["tools"] if t["functionDeclarations"][0]["name"] not in CUT_TOOLS]
    note(run, "dropped tools %s" % ", ".join(sorted(CUT_TOOLS)))
    if r["systemInstruction"]["parts"][0]["text"].startswith("<Agent System Instructions>"):
        r["tools"] = [t for t in r["tools"] if t["functionDeclarations"][0]["name"] != "generate_image"]
        note(run, "subagent tools: dropped generate_image (agy's image backend; the root has no such tool either)")
    si = json.loads(json.dumps(r["systemInstruction"]))
    t = si["parts"][0]["text"]
    si["parts"][0]["text"] = agy_sub_system(run, t) if t.startswith("<Agent System Instructions>") else agy_system(run, t)
    r["systemInstruction"] = si
    contents = []
    for c in r["contents"]:
        c = json.loads(json.dumps(c))
        if any("due to server restart" in p.get("text", "") for p in c["parts"]):
            note(run, "dropped the server-restart SYSTEM_MESSAGE (agy restarted its process between the runs)")
            continue
        for p in c["parts"]:
            fr = p.get("functionResponse")
            if fr and "output" in fr["response"] and "\r\n" in fr["response"]["output"]:
                fr["response"]["output"] = fr["response"]["output"].replace("\r\n", "\n")
                note(run, "command output: \\r\\n -> \\n (agy runs commands on a PTY, we use pipes)")
            if "\r\n" in p.get("text", "") and "<SYSTEM_MESSAGE>" in p["text"]:
                p["text"] = p["text"].replace("\r\n", "\n")
                note(run, "command output: \\r\\n -> \\n (agy runs commands on a PTY, we use pipes)")
            if "<CONTEXT_SUMMARY>" in p.get("text", "") and "\n# Conversation Logs\n" in p["text"]:
                p["text"] = re.sub(r"\n# Conversation Logs\n.*?`\n(?=</CONTEXT_SUMMARY>)", "", p["text"], flags=re.S)
                note(run, "<CONTEXT_SUMMARY>: no # Conversation Logs section (agy's transcript files are not written here)")
        is_fr = all("functionResponse" in p for p in c["parts"])
        if is_fr and not FR_MODEL:
            note(run, "functionResponse contents: role model -> user, one content per step (public API convention; --function-response-role model keeps agy's form)")
            if contents and contents[-1]["role"] == "user" and all("functionResponse" in p for p in contents[-1]["parts"]):
                contents[-1]["parts"].extend(c["parts"])
                continue
            c["role"] = "user"
        contents.append(c)
    r["contents"] = contents
    return r


def normalize(o, ctx):
    if isinstance(o, dict):
        return {k: normalize(v, ctx) for k, v in o.items()}
    if isinstance(o, list):
        return [normalize(v, ctx) for v in o]
    if isinstance(o, str):
        s = o
        for real, ph in ctx:
            s = s.replace(real, ph)
        s = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d[+-]\d\d:\d\d", "<LOCAL_TIME>", s)
        s = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", "<UTC_TIME>", s)
        s = re.sub(r"\nLast progress: \d+s ago\n", "\nLast progress: <N>s ago\n", s)
        s = re.sub(r"The USER's OS version is \w+\.", "The USER's OS version is <OS>.", s)
        s = re.sub(r"Operating System: \w+\. Shell: [\w.-]+\.", "Operating System: <OS>. Shell: <SHELL>.", s)
        return s
    return o


def first_diff(a, b, path="$"):
    if type(a) != type(b):
        return path, a, b
    if isinstance(a, dict):
        for k in list(a) + [k for k in b if k not in a]:
            if k not in a or k not in b:
                return path + "." + k, a.get(k, "<missing>"), b.get(k, "<missing>")
            d = first_diff(a[k], b[k], path + "." + k)
            if d:
                return d
        return None
    if isinstance(a, list):
        for i in range(max(len(a), len(b))):
            if i >= len(a) or i >= len(b):
                return "%s[%d]" % (path, i), a[i] if i < len(a) else "<missing>", b[i] if i < len(b) else "<missing>"
            d = first_diff(a[i], b[i], "%s[%d]" % (path, i))
            if d:
                return d
        return None
    if a != b:
        if isinstance(a, str) and isinstance(b, str):
            i = next((j for j in range(min(len(a), len(b))) if a[j] != b[j]), min(len(a), len(b)))
            return path + " @char %d" % i, a[max(0, i - 120):i + 200], b[max(0, i - 120):i + 200]
        return path, a, b
    return None


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def run_one(run):
    base = os.path.realpath(tempfile.mkdtemp(prefix="agy-cmp-"))
    ws, home, app = (os.path.join(base, d) for d in ("ws", "home", "app"))
    os.makedirs(ws)
    open(os.path.join(ws, "hello.txt"), "w").write("hello world\n")
    if run in ("files", "files2"):
        open(os.path.join(ws, "big.txt"), "w").write("".join("line %04d: %s\n" % (i, "abcdefghij" * 9) for i in range(1, 1001)))
        open(os.path.join(ws, "short.txt"), "w").write("\n".join("s%d" % i for i in range(1, 1001)))
        open(os.path.join(ws, "empty.txt"), "w").close()
        open(os.path.join(ws, "exist.txt"), "w").write("old")
        os.makedirs(os.path.join(ws, "sub"))
        open(os.path.join(ws, "sub/a.txt"), "w").write("a\n")
    sk = os.path.join(home, ".gemini/skills/example-skill")
    os.makedirs(sk)
    open(os.path.join(sk, "SKILL.md"), "w").write("---\nname: example-skill\ndescription: An example skill for the comparison run.\n---\n\nExample.\n")
    mcp = os.path.join(base, "mcp.json")
    json.dump({"mcpServers": {"example": {"command": sys.executable, "args": [os.path.join(HERE, "scripts/agy_mcp_mock.py")]}}}, open(mcp, "w"))
    caps = json.load(open(os.path.join(CAP, run + ".requests.json")))
    sub_caps = []
    if isinstance(caps, dict):
        caps, sub_caps = caps["root"], caps["sub"]
    if run == "compact":
        script = json.load(open(os.path.join(CAP, "edit.replies.json")))["stream"] + json.load(open(os.path.join(CAP, "compact.replies.json")))["stream"]
        # requests 1-3 are the edit run's, the 4th is the checkpoint
        caps = json.load(open(os.path.join(CAP, "edit.requests.json"))) + caps
    else:
        script = json.load(open(os.path.join(CAP, run + ".replies.json")))["stream"]
    full = {"stream": script}
    if sub_caps:
        full["sub"] = json.load(open(os.path.join(CAP, run + ".replies.json")))["sub"]
    for key, d in DELAYS.get(run, {}).items():
        for i, ms in d.items():
            full[key][i] = {"delay_ms": ms, "chunks": full[key][i]}
    sp = os.path.join(base, "script.json")
    open(sp, "w").write(json.dumps(full).replace("<WS>", ws))
    log = os.path.join(base, "mock.jsonl")
    port = free_port()
    mock = subprocess.Popen([sys.executable, os.path.join(HERE, "scripts/gemini_mock.py"), str(port), sp, log])
    for _ in range(50):
        try:
            socket.create_connection(("127.0.0.1", port), 0.2).close()
            break
        except OSError:
            time.sleep(0.1)
    cmd = [BIN, "exec", "--base-url", "http://127.0.0.1:%d" % port, "--api-key", "fake", "--model", "gemini-4-neon", "--effort", "medium",
           "--workdir", ws, "--app-data-dir", app, "--skills-dir", os.path.join(home, ".gemini/skills"), "--mcp-config", mcp]
    if FR_MODEL:
        cmd += ["--function-response-role", "model"]
    prompt = PROMPTS.get(run) or re.search(r"<USER_REQUEST>\n(.*?)\n</USER_REQUEST>", caps[0]["request"]["contents"][0]["parts"][0]["text"], re.S).group(1)
    out = subprocess.run(cmd + [prompt], cwd=ws, capture_output=True, text=True, timeout=180)
    mock.terminate()
    mock.wait()
    if out.returncode != 0:
        print(out.stdout[-3000:], out.stderr[-3000:])
        return False, "exec exited %d" % out.returncode
    entries = [json.loads(l) for l in open(log)]
    every = [json.loads(e["body"]) for e in entries if "streamGenerateContent" in e["path"]]
    is_sub = lambda b: b["systemInstruction"]["parts"][0]["text"].startswith("<Agent System Instructions>")
    ours = [b for b in every if not is_sub(b)]
    ours_sub = [b for b in every if is_sub(b)]
    ua = {e["headers"].get("user-agent", "") for e in entries}
    conv = re.search(r"Conversation ID: (\S+)", ours[0]["systemInstruction"]["parts"][0]["text"]).group(1)
    ctx = [(ws, "<WS>"), (app, "<APP_DATA_DIR>"), (home, "<HOME>"), (conv, "<CONV_ID>")]
    if ours_sub:
        m = re.search(r"Conversation ID: (\S+)", ours_sub[0]["systemInstruction"]["parts"][0]["text"])
        if not m:
            return False, "subagent prompt without a Conversation ID:\n" + ours_sub[0]["systemInstruction"]["parts"][0]["text"][:1500]
        ctx.insert(0, (m.group(1), "<SUB_ID>"))
    if len(ours) != len(caps) or len(ours_sub) != len(sub_caps):
        return False, "%d+%d requests, the capture has %d+%d (root+subagent)" % (len(ours), len(ours_sub), len(caps), len(sub_caps))
    pairs = [("", i, o, c) for i, (o, c) in enumerate(zip(ours, caps))] + [("sub ", i, o, c) for i, (o, c) in enumerate(zip(ours_sub, sub_caps))]
    for tag, i, o, c in pairs:
        a = normalize(o, ctx)
        b = normalize(capture_side(run, c), ctx)
        d = first_diff(a, b)
        if d:
            json.dump(a, open(os.path.join(base, "ours_%s%d.json" % (tag.strip(), i)), "w"), indent=1, ensure_ascii=False)
            json.dump(b, open(os.path.join(base, "agy_%s%d.json" % (tag.strip(), i)), "w"), indent=1, ensure_ascii=False)
            return False, tag + "request %d differs at %s\n  ours: %r\n  agy:  %r\n  (normalized bodies in %s)" % (i + 1, d[0], d[1], d[2], base)
    shutil.rmtree(base, ignore_errors=True)
    return True, "%d requests equal (user-agent %s)" % (len(ours) + len(ours_sub), ", ".join(sorted(ua)))


ok = True
for run in RUNS:
    good, msg = run_one(run)
    ok &= good
    print("%-8s %s %s" % (run, "OK  " if good else "FAIL", msg))
    for n in notes.get(run, []):
        print("         intentional: " + n)
sys.exit(0 if ok else 1)
