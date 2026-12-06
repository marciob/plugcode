#!/usr/bin/env python3
"""A small legacy MCP origin for tests/e2e.py that records and returns what it received.

    echomcp.py stdio      --name N --log FILE
    echomcp.py http PORT  --name N --log FILE

Tools: `allowed` and `secret`. Prompt: `pub`. Resource: spy://N/pub. Each answer has the
params (and the HTTP headers) that this server received, as JSON text. Each request is
also written to FILE as one JSON line, with all the values of the keys `name` and `uri`
in params (a JSON reader that takes the first of two equal keys and one that takes the
last can differ; the log has both)."""
import http.server, json, sys, threading

ARGS = sys.argv[1:]
NAME = ARGS[ARGS.index("--name") + 1]
LOG = open(ARGS[ARGS.index("--log") + 1], "a")
LOCK = threading.Lock()


def pairs_of(text):
    """All (key, value) pairs of the params object, and True if a key is there two times."""
    found = {"names": [], "uris": [], "dup": False}

    def hook(pairs):
        keys = [k for k, _ in pairs]
        if len(set(keys)) != len(keys):
            found["dup"] = True
        return pairs

    try:
        top = json.loads(text, object_pairs_hook=hook)
    except ValueError:
        return found
    params = next((v for k, v in top if k == "params"), None) if isinstance(top, list) else None
    if isinstance(params, list):
        found["names"] = [v for k, v in params if k == "name" and not isinstance(v, list)]
        found["uris"] = [v for k, v in params if k == "uri" and not isinstance(v, list)]
    return found


def handle(text, headers=None):
    """Return the answer for one message as JSON text, or None."""
    try:
        m = json.loads(text)
    except ValueError:
        return None
    if not isinstance(m, dict) or "method" not in m:
        return None
    method, params = m["method"], m.get("params")
    with LOCK:
        LOG.write(json.dumps(dict(pairs_of(text), method=method, params=params, headers=headers)) + "\n")
        LOG.flush()
    if "id" not in m:
        return None
    seen = json.dumps({"server": NAME, "method": method, "params": params, "headers": headers})
    p = params if isinstance(params, dict) else {}
    if method == "initialize":
        r = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}, "prompts": {}, "resources": {}}, "serverInfo": {"name": NAME, "version": "1"}}
    elif method == "tools/list":
        r = {"tools": [{"name": n, "description": n, "inputSchema": {"type": "object", "properties": {}}} for n in ("allowed", "secret")]}
    elif method == "tools/call" and p.get("name") in ("allowed", "secret"):
        r = {"content": [{"type": "text", "text": seen}]}
    elif method == "prompts/list":
        r = {"prompts": [{"name": "pub", "description": "A prompt."}]}
    elif method == "prompts/get" and p.get("name") == "pub":
        r = {"messages": [{"role": "user", "content": {"type": "text", "text": seen}}]}
    elif method == "resources/list":
        r = {"resources": [{"uri": "spy://%s/pub" % NAME, "name": "pub"}]}
    elif method == "resources/templates/list":
        r = {"resourceTemplates": []}
    elif method == "resources/read":
        r = {"contents": [{"uri": str(p.get("uri")), "text": seen}]}
    elif method == "ping":
        r = {}
    else:
        code = -32601 if method not in ("tools/call", "prompts/get") else -32602
        return json.dumps({"jsonrpc": "2.0", "id": m["id"], "error": {"code": code, "message": "Not found: %s" % method}})
    return json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r})


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _send(self, status, body=b""):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self._send(405)

    def do_POST(self):
        text = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode("utf-8", "replace")
        out = handle(text, {k.lower(): v for k, v in self.headers.items()})
        self._send(202 if out is None else 200, b"" if out is None else out.encode())


if ARGS[0] == "http":
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", int(ARGS[1])), H)
    srv.daemon_threads = True
    srv.serve_forever()
else:
    for line in sys.stdin:
        out = handle(line)
        if out is not None:
            print(out, flush=True)
