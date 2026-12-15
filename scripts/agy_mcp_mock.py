#!/usr/bin/env python3
"""A tiny stdio MCP server for scripts/compare-agy.sh: server `example`, tools echo and add
(the neutral server the agy fixtures' <mcp_servers> section lists)."""
import json, sys

TOOLS = [
    {"name": "echo", "description": "Echo the given text back.",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "add", "description": "Add two numbers.",
     "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}},
]


def reply(i, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": i, "result": result}) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if "id" not in m:
        continue
    meth, p = m.get("method"), m.get("params") or {}
    if meth == "initialize":
        reply(m["id"], {"protocolVersion": p.get("protocolVersion", "2025-06-18"), "capabilities": {"tools": {}},
                        "serverInfo": {"name": "example", "version": "0"}})
    elif meth == "tools/list":
        reply(m["id"], {"tools": TOOLS})
    elif meth == "tools/call":
        a = p.get("arguments") or {}
        text = a.get("text", "") if p.get("name") == "echo" else str(a.get("a", 0) + a.get("b", 0))
        reply(m["id"], {"content": [{"type": "text", "text": text}]})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32601, "message": "method not found"}}) + "\n")
        sys.stdout.flush()
