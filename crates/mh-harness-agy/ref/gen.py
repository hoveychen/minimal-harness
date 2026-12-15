#!/usr/bin/env python3
"""Regenerate the agy-like upstream texts and the comparison fixtures from a local agy 1.5.12 capture.

The capture (not in the repository) is what mitmproxy + export.py wrote for three runs of
`agy -p ... --dangerously-skip-permissions` (Gemini 4 Neon, effort medium):
  out1/  read_file -> edit_file -> done           ("Change world to gemini in hello.txt")
  out2/  /compact of the out1 conversation         (requestType checkpoint)
  out3/  read_file error, run_command, write_file, edit_file error

  python3 -I ref/gen.py /tmp/mh-agy-cap          (run from crates/mh-harness-agy)

Writes:
  src/upstream/system.md       the system prompt, as rendered for this account (generic-system-prompt=true,
                               the other three template experiments false), with the cuts listed in
                               UPSTREAM.md applied and {{...}} slots for what the harness fills at runtime
  src/upstream/tools.json      the 13 kept tool declarations, verbatim, in agy's order
  src/upstream/checkpoint.md   the checkpoint (compaction) prompt
  ref/agy-capture/*.json       the captured requests and SSE replies, personal details replaced by
                               placeholders (<HOME>, <APP_DATA_DIR>, <WS>, <CONV_ID>, ...)
"""
import json, os, re, sys

CAP = sys.argv[1] if len(sys.argv) > 1 else "/tmp/mh-agy-cap"
HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CUT_TOOLS = {"schedule", "search_web", "run_workflow", "swarm"}


def must_replace(s, old, new, count=1):
    assert s.count(old) == count, (old[:80], s.count(old))
    return s.replace(old, new)


def section(s, tag):
    a = s.index("<%s>" % tag)
    b = s.index("</%s>" % tag) + len("</%s>" % tag) + 1  # with its newline
    return a, b


# ---------- system prompt ----------
sp = json.load(open(os.path.join(CAP, "out1/021_streamGenerateContent.json")))["req_body"]["request"]["systemInstruction"]["parts"][0]["text"]
s = sp
# <conversation_transcript>: agy's own transcript files under <appDataDir>/brain; we write none.
a, b = section(s, "conversation_transcript")
s = s[:a] + s[b:]
# <slash_commands>: only /compact exists here.
a = s.index("Available slash commands you can recommend to the user:\n")
b = s.index("</slash_commands>")
lines = [l for l in s[a:b].split("\n") if not l.startswith("- /") or l.startswith("- /compact:")]
s = s[:a] + "\n".join(lines) + s[b:]
s = must_replace(s, "(e.g., typing `/goal` or `/schedule`)", "(e.g., typing `/compact`)")
s = must_replace(s, '(e.g., "You can use the `/goal` command to...")', '(e.g., "You can use the `/compact` command to...")')
# <messaging>: no user-queued messages (a busy session refuses new input).
s = must_replace(s, "from: agents, background tasks, user-queued messages.", "from: agents, background tasks.")
s = must_replace(s, "- A **user-queued message** is ready to be dequeued\n", "")
# <mcp_servers>: rendered from the configured servers (left out without any).
a, b = section(s, "mcp_servers")
mcp = s[a:b]
s = s[:a] + "{{MCP_SERVERS}}" + s[b:]
mcp_head = mcp[: mcp.index("```\n# <serverName>")] + "```\n# <serverName>\nEager:\n<toolName>\nLazy:\n<toolName>\n```\n"
# <subagents>: `research` (web search, read-only sandbox) and `image-generator` are agy runtime agents.
s = re.sub(r"- research: [^\n]*\n", "", s)
s = re.sub(r"- image-generator: [^\n]*\n", "", s)
# <skills>: the list comes from the skill directories found at startup.
a = s.index("\nIf a skill seems relevant")
b = s.index("\n\n</skills>")
s = s[:a] + "{{SKILLS}}" + s[b:]
# <user_information>
a = s.index("The USER's OS version is ")
b = s.index("</user_information>")
s = s[:a] + (
    "The USER's OS version is {{OS}}.\nActive Workspaces:\n{{WORKSPACES}}Command Working Directory: {{CWD}}\n"
    "Files relating to the user's requests should be written in the locations listed above. Avoid writing project files to tmp, in the .gemini dir, or directly to the Desktop and similar folders unless explicitly asked.\n"
    "App Data Directory: {{APP_DATA_DIR}}\nConversation ID: {{CONVERSATION_ID}}\nArtifact Directory Path: {{APP_DATA_DIR}}/brain/{{CONVERSATION_ID}}\n"
) + s[b:]
assert "hoveychen" not in s and "fleet" not in s
open(os.path.join(HERE, "src/upstream/system.md"), "w").write(s)
open(os.path.join(HERE, "src/upstream/mcp_head.md"), "w").write(mcp_head)

# ---------- tools ----------
tools = json.load(open(os.path.join(CAP, "tools1.json")))
kept = [t for t in tools if t["name"] not in CUT_TOOLS]
assert len(kept) == 13
for t in kept:
    if t["name"] == "run_command":
        t["description"] = must_replace(t["description"], "Operating System: mac. Shell: zsh.", "Operating System: {{OS}}. Shell: {{SHELL}}.")
open(os.path.join(HERE, "src/upstream/tools.json"), "w").write(json.dumps(kept, ensure_ascii=False, separators=(",", ":")))

# ---------- checkpoint prompt ----------
ck = json.load(open(os.path.join(CAP, "out2/021_streamGenerateContent.json")))["req_body"]["request"]["contents"][-1]["parts"][0]["text"]
tail = "\n\nON-DEMAND COMPACTION:\nThe user triggered this compaction. Follow any instructions in their latest message, if present."
assert ck.endswith(tail)
open(os.path.join(HERE, "src/upstream/checkpoint.md"), "w").write(ck[: -len(tail)])
open(os.path.join(HERE, "src/upstream/checkpoint_on_demand.md"), "w").write(tail)

# ---------- fixtures ----------
PERSONAL_SKILLS = re.compile(r"- (fleet|image-generation|netferry-tunnel) \(<HOME>/\.gemini/skills/[^\n]*\n")


SUB_IDS = {"13271465-5116-4455-bf70-306ff7310d2a"}  # out6: the echoer subagent's conversation
CONV_IDS = {"2da471d9-0d27-4510-84cf-df187abf3bf9", "29959935-2cf1-44fb-9733-57929955bfac"}  # grows with every request seen


def scrub(t):
    t = t.replace("/Users/hoveychen/.gemini/antigravity-cli", "<APP_DATA_DIR>").replace("/Users/hoveychen", "<HOME>")
    t = re.sub(r"/tmp/mh-agy-cap/ws\d*", "<WS>", t)
    for sid in SUB_IDS:
        t = t.replace(sid, "<SUB_ID>")
    CONV_IDS.update(c for c in re.findall(r"cascade_id\": \"([0-9a-f-]{36})", t) if c not in SUB_IDS)
    for cid in CONV_IDS:
        t = t.replace(cid, "<CONV_ID>")
    for tid in set(re.findall(r"trajectory_id\": \"([0-9a-f-]{36})", t)):
        t = t.replace(tid, "<TRAJECTORY_ID>")
    t = re.sub(r"\"sessionId\": \"-?\d+\"", "\"sessionId\": \"<SESSION_ID>\"", t)
    return t


def scrub_request(req):
    r = json.loads(scrub(json.dumps(req, ensure_ascii=False)))
    si = r["request"]["systemInstruction"]["parts"][0]
    x = si["text"]
    if "<mcp_servers>" not in x:  # a subagent's prompt has neither MCP servers nor skills
        assert "hoveychen" not in json.dumps(r) and "fleet" not in json.dumps(r), "personal details left"
        return r
    # personal MCP servers -> one neutral server (`example`, lazy tools echo and add; scripts/agy_mcp_mock.py)
    a, b = section(x, "mcp_servers")
    m = x[a:b]
    m = m[: m.index("```\n# <serverName>")] + "```\n# <serverName>\nEager:\n<toolName>\nLazy:\n<toolName>\n```\n# example\nLazy:\necho\nadd\n</mcp_servers>\n"
    x = x[:a] + m + x[b:]
    # personal skills -> one neutral skill
    n = len(PERSONAL_SKILLS.findall(x))
    assert n == 3, n
    x = PERSONAL_SKILLS.sub("", x, count=2)
    x = PERSONAL_SKILLS.sub("- example-skill (<HOME>/.gemini/skills/example-skill/SKILL.md): An example skill for the comparison run.\n", x)
    si["text"] = x
    assert "hoveychen" not in json.dumps(r) and "fleet" not in json.dumps(r), "personal details left"
    return r


SENSITIVE = ("/Users/hoveychen", "/tmp/mh-agy-cap/ws") + tuple(SUB_IDS)


def lone_text(c):
    parts = c.get("candidates", [{}])[0].get("content", {}).get("parts", [])
    return parts[0] if len(parts) == 1 and set(parts[0]) <= {"text", "thought"} else None


def replies(resp_body):
    out = []
    for line in resp_body.split("\n"):
        if line.startswith("data: "):
            j = json.loads(line[6:])
            if j.get("response"):
                out.append(j["response"])
    # a path or id split across two streamed chunks would survive scrub(): move the earlier
    # chunk's text into the next one (the harness concatenates them all the same)
    i = 0
    while i + 1 < len(out):
        a, b = lone_text(out[i]), out[i + 1].get("candidates", [{}])[0].get("content", {}).get("parts", [])
        if a and b and "text" in b[0] and a.get("thought") == b[0].get("thought"):
            joined = a["text"] + b[0]["text"]
            sens = SENSITIVE + tuple(CONV_IDS)
            if any(x in joined and x not in a["text"] and x not in b[0]["text"] for x in sens) or any(a["text"].endswith(x[:k]) for x in sens for k in range(4, len(x))):
                b[0]["text"] = joined
                del out[i]
                continue
        i += 1
    return json.loads(scrub(json.dumps(out, ensure_ascii=False)))


D = os.path.join(HERE, "ref/agy-capture")


def load(files):
    reqs, reps = [], []
    for f in files:
        d = json.load(open(os.path.join(CAP, f + "_streamGenerateContent.json")))
        reqs.append(scrub_request(d["req_body"]))
        reps.append(replies(d["resp_body"]))
    return reqs, reps


# Later captures (agy 1.5.12, same account and model), one stream-json session each:
#   out4  files (conv 509dacc0) and files2 (conv 97ac9e44): read_file/write_file edge cases
#   out5  bg: background run_command, manage_task list/status/send_input/kill, notifications
#   out6  sub: define_subagent/invoke_subagent/manage_subagents/send_message; the echoer's
#         own requests (030, 036) are the "sub" stream
#   out7  compact2: edit + daemon task, /compact, then one more turn (<CONTEXT_SUMMARY>)
#   out8  ask: ask_question in -p mode (answered empty)
RUNS = {
    "edit": ["out1/021", "out1/022", "out1/024"],
    "compact": ["out2/021"],
    "tools": ["out3/021", "out3/023", "out3/024", "out3/026", "out3/028"],
    "files": ["out4/0%s" % n for n in ("23", "24", "27", "30", "33", "34", "37", "38")],
    "files2": ["out4/0%s" % n for n in ("65", "66", "68", "70", "71")],
    "bg": ["out5/0%s" % n for n in ("22", "23", "26", "28", "30", "31", "33", "35", "37", "42")],
    "sub": ["out6/0%s" % n for n in ("22", "24", "27", "28", "32", "33", "38", "40")],
    "ask": ["out8/024", "out8/026"],
    "compact2": ["out7/0%s" % n for n in ("24", "26", "29", "31", "33")],
}
SUB_STREAM = {"sub": ["out6/030", "out6/036"]}
for run, files in RUNS.items():
    reqs, reps = load(files)
    rep = {"stream": reps}
    if run in SUB_STREAM:
        sreqs, sreps = load(SUB_STREAM[run])
        reqs = {"root": reqs, "sub": sreqs}
        rep["sub"] = sreps
    json.dump(reqs, open(os.path.join(D, run + ".requests.json"), "w"), ensure_ascii=False, indent=1)
    json.dump(rep, open(os.path.join(D, run + ".replies.json"), "w"), ensure_ascii=False, indent=1)
print("ok")
