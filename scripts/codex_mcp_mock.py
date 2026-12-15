#!/usr/bin/env python3
"""A stdio MCP server for scripts/compare-codex.sh (cm-mcp): server `docs`, no instructions, tools
whose schemas exercise codex's TypeScript declarations (property comments, enums, const, anyOf,
arrays, nested objects, $ref, outputSchema), a tool answering with a JSON-RPC error, a tool with a
name that needs sanitizing, and resources / resource templates."""
import json, sys

TOOLS = [
    {"name": "search", "title": "Search docs",
     "description": "Search the documentation.\nReturns ranked hits.",
     "inputSchema": {"type": "object", "properties": {
         "query": {"type": "string", "description": "Words to look for."},
         "limit": {"type": "integer", "description": "At most this many hits.\n\n  Default 5.  ", "default": 5},
         "kind": {"enum": ["guide", "api", "faq"]},
         "lang": {"const": "en"},
         "tags": {"type": "array", "items": {"type": "string"}},
         "range": {"type": "object", "properties": {"from": {"type": "number"}, "to": {"type": ["number", "null"]}}, "required": ["from"], "additionalProperties": False},
         "filter": {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/Filter"}]},
         "flags": {"type": "array"},
         "meta-data": {"type": "object", "additionalProperties": {"type": "string"}}},
         "required": ["query"],
         "$defs": {"Filter": {"type": "object", "properties": {"field": {"type": "string"}, "value": {}}}, "Unused": {"type": "string"}}},
     "outputSchema": {"type": "object", "properties": {"hits": {"type": "array", "items": {"type": "object", "properties": {"id": {"type": "string"}, "score": {"type": "number"}}, "required": ["id", "score"]}}}, "required": ["hits"]}},
    {"name": "fail", "description": "Always fails.", "inputSchema": {"type": "object", "properties": {}}},
    {"name": "get.item", "inputSchema": {"type": "object"}},
]


def answer(mid, method, p):
    if method == "initialize":
        return {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}, "resources": {}}, "serverInfo": {"name": "docs", "version": "1.0.0"}}
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "tools/call":
        name, args = p.get("name"), p.get("arguments") or {}
        if name == "search":
            hits = [{"id": "guide/intro", "score": 0.9}, {"id": "api/search", "score": 0.5}][: args.get("limit", 5)]
            return {"content": [{"type": "text", "text": json.dumps({"hits": hits})}], "structuredContent": {"hits": hits}, "_meta": {"trace": "t1"}}
        if name == "fail":
            return {"error": {"code": -32000, "message": "docs backend is down"}}
        if name == "get.item":
            return {"content": [{"type": "text", "text": "item " + json.dumps(args, sort_keys=True)}, {"type": "resource_link", "uri": "docs://guide/intro", "name": "intro"}]}
        return {"error": {"code": -32602, "message": "unknown tool"}}
    if method == "resources/list":
        return {"resources": [{"uri": "docs://guide/intro", "name": "intro", "mimeType": "text/markdown", "description": "Getting started"}]}
    if method == "resources/templates/list":
        return {"resourceTemplates": [{"uriTemplate": "docs://api/{name}", "name": "api", "description": "One API page"}]}
    if method == "resources/read":
        if p.get("uri") == "docs://guide/intro":
            return {"contents": [{"uri": "docs://guide/intro", "mimeType": "text/markdown", "text": "# Intro\nWelcome."}]}
        return {"error": {"code": -32002, "message": "resource not found"}}
    return {"error": {"code": -32601, "message": "method not found"}}


for line in sys.stdin:
    if not line.strip():
        continue
    m = json.loads(line)
    if "id" not in m:
        continue
    r = answer(m["id"], m.get("method"), m.get("params") or {})
    msg = {"jsonrpc": "2.0", "id": m["id"]}
    if isinstance(r, dict) and set(r) == {"error"}:
        msg["error"] = r["error"]
    else:
        msg["result"] = r
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()
