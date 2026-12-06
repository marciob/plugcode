#!/usr/bin/env python3
"""A very small legacy stdio MCP server for tests/e2e.py. Its one tool, `env`, returns
the environment of this process as JSON. Options: --ignore-term (ignore SIGTERM),
--stay (do not stop when stdin closes; stops by itself after 90 s)."""
import json, os, signal, sys, time

if "--ignore-term" in sys.argv:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if not isinstance(m, dict) or "id" not in m or "method" not in m:
        continue
    me = m["method"]
    if me == "initialize":
        r = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": {"name": "envmcp", "version": "1"}}
    elif me == "tools/list":
        r = {"tools": [{"name": "env", "description": "Return the environment.", "inputSchema": {"type": "object", "properties": {}}}]}
    elif me == "tools/call":
        r = {"content": [{"type": "text", "text": json.dumps(dict(os.environ))}]}
    elif me == "ping":
        r = {}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32601, "message": "Method not found: " + me}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
if "--stay" in sys.argv:
    time.sleep(90)
