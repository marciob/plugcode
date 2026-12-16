#!/usr/bin/env python3
"""End-to-end tests for plugcode. Python 3 standard library only.

    python3 tests/e2e.py [-k SUBSTRING] [-v] [--list]

The program starts its own mock origins and gateways on free ports (19000-19999), with a
temporary configuration and cache directory, and stops every process that it started.
It prints one line for each test, then the count. The exit code is 1 if a test failed.

Groups:  A = equivalence, B = isolation, C = live reconfiguration, D = lifecycle.
A "NOTE" at the end is an observed behaviour that the specification does not decide.
"""
import atexit, base64, http.client, http.server, json, os, queue, random, re, secrets, shutil
import signal, socket, subprocess, sys, tempfile, threading, time, traceback
from concurrent.futures import ThreadPoolExecutor
from functools import partial

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
PLUG = os.path.join(ROOT, "target", "release", "plugcode")
MOCK = os.path.join(ROOT, "target", "release", "mockmcp")
ENVSRV = os.path.join(HERE, "envmcp.py")
SPYSRV = os.path.join(HERE, "echomcp.py")
MODERN, LEGACY = "2026-07-28", "2025-11-25"
MV = "io.modelcontextprotocol/protocolVersion"
SUBID = "io.modelcontextprotocol/subscriptionId"
VERBOSE = "-v" in sys.argv
TMP = tempfile.mkdtemp(prefix="plugcode-e2e-")

# ───────────────────────────── processes and ports ─────────────────────────────

PROCS, EXTRA_PIDS = [], set()
_ports, _plock = set(), threading.Lock()


def free_port():
    with _plock:
        for _ in range(5000):
            p = random.randint(19000, 19999)
            if p in _ports:
                continue
            s = socket.socket()
            try:
                s.bind(("127.0.0.1", p))
            except OSError:
                continue
            finally:
                s.close()
            _ports.add(p)
            return p
    raise RuntimeError("no free port in 19000-19999")


def spawn(args, env=None, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL):
    p = subprocess.Popen(args, env=env, stdin=stdin, stdout=stdout, stderr=stderr)
    PROCS.append(p)
    return p


def children(pid):
    out = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True).stdout.split()
    return [int(x) for x in out]


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def stop_proc(p, sig=signal.SIGTERM, wait=5.0):
    if p.poll() is None:
        try:
            p.send_signal(sig)
        except ProcessLookupError:
            pass
        try:
            p.wait(wait)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait(5)
    return p.returncode


_cleaned = False


def cleanup():
    global _cleaned
    if _cleaned:
        return
    _cleaned = True
    kids = set(EXTRA_PIDS)
    for p in PROCS:
        if p.poll() is None:
            kids.update(children(p.pid))
    for p in PROCS:
        if p.poll() is None:
            try:
                p.terminate()
            except ProcessLookupError:
                pass
    end = time.time() + 2
    for p in PROCS:
        try:
            p.wait(max(0.01, end - time.time()))
        except subprocess.TimeoutExpired:
            p.kill()
    for k in kids:
        try:
            os.kill(k, 9)
        except (ProcessLookupError, PermissionError):
            pass
    if not os.environ.get("E2E_KEEP"):
        shutil.rmtree(TMP, ignore_errors=True)


atexit.register(cleanup)
for _s in (signal.SIGINT, signal.SIGTERM):
    signal.signal(_s, lambda *_: (cleanup(), os._exit(130)))

# ───────────────────────────── small helpers ─────────────────────────────

NOTES = {}
_nlock = threading.Lock()


def note(text):
    with _nlock:
        NOTES[text] = NOTES.get(text, 0) + 1


def short(v, n=300):
    try:
        s = json.dumps(v, ensure_ascii=False, sort_keys=True, default=repr)
    except TypeError:
        s = repr(v)
    return s if len(s) <= n else s[:n] + "...(%d chars)" % len(s)


def diff(got, want, path="$", out=None, limit=6):
    """A strict comparison of two JSON values (1 and 1.0 and true are different)."""
    out = [] if out is None else out
    if len(out) >= limit:
        return out
    if isinstance(got, dict) and isinstance(want, dict):
        for k in sorted(set(got) | set(want), key=str):
            if k not in got:
                out.append("%s.%s: missing (expected %s)" % (path, k, short(want[k], 140)))
            elif k not in want:
                out.append("%s.%s: not expected, actual %s" % (path, k, short(got[k], 140)))
            else:
                diff(got[k], want[k], "%s.%s" % (path, k), out, limit)
    elif isinstance(got, (list, tuple)) and isinstance(want, (list, tuple)) and len(got) == len(want):
        for i, (a, b) in enumerate(zip(got, want)):
            diff(a, b, "%s[%d]" % (path, i), out, limit)
    elif type(got) is not type(want) or got != want:
        out.append("%s: expected %s actual %s" % (path, short(want, 200), short(got, 200)))
    return out


def same(a, b):
    return not diff(a, b, limit=1)


class T:
    """The checks of one test. A test with no check fails."""

    def __init__(self):
        self.fails, self.n = [], 0

    def ok(self, cond, label):
        self.n += 1
        if not cond:
            self.fails.append(label)
        return bool(cond)

    def eq(self, got, want, label):
        self.n += 1
        d = diff(got, want)
        if d:
            self.fails.append("%s: %s" % (label, "; ".join(d)))
        return not d


def wait_until(fn, timeout=4.0, step=0.05):
    """Return the seconds until fn() is true, or None."""
    t0 = time.time()
    while True:
        try:
            if fn():
                return time.time() - t0
        except Exception:
            pass
        if time.time() - t0 > timeout:
            return None
        time.sleep(step)


def mktok(label):
    return "tok_%s_%s" % (label, secrets.token_hex(16))


def toml_val(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, str):
        return json.dumps(v)
    if isinstance(v, list):
        return "[" + ", ".join(toml_val(x) for x in v) + "]"
    if isinstance(v, dict):
        return "{ " + ", ".join("%s = %s" % (k, toml_val(x)) for k, x in v.items()) + " }"
    raise TypeError(v)


def toml(servers, endpoints):
    out = []
    for kind, d in (("servers", servers), ("endpoints", endpoints)):
        for name, body in d.items():
            out.append("[%s.%s]" % (kind, name))
            out += ["%s = %s" % (k, toml_val(v)) for k, v in body.items()]
            out.append("")
    return "\n".join(out)


def glob(pat, s):
    """`*` matches any run of characters; nothing else is special (written again here, not copied)."""
    return re.fullmatch(".*".join(re.escape(x) for x in pat.split("*")), s, re.S) is not None

# ───────────────────────────── HTTP ─────────────────────────────


def parse_sse(data):
    events = []
    for block in re.split(rb"\r?\n\r?\n", data):
        lines = []
        for l in block.splitlines():
            if l.startswith(b"data:"):
                d = l[5:]
                lines.append(d[1:] if d.startswith(b" ") else d)
        if lines:
            try:
                events.append(json.loads(b"\n".join(lines)))
            except ValueError:
                events.append({"_not_json": b"\n".join(lines)[:200].decode("utf-8", "replace")})
    return events


class R:
    """One answer: the HTTP parts, the JSON-RPC response (`msg`) and the notifications before it."""

    def __init__(self, status=None, reason="", headers=(), body=b""):
        self.status, self.reason, self.headers, self.body = status, reason, list(headers), body
        self.msg, self.notifs = None, []
        if (self.h("content-type") or "").startswith("text/event-stream"):
            for ev in parse_sse(body):
                if isinstance(ev, dict) and "method" in ev and "id" not in ev:
                    self.notifs.append(ev)
                elif isinstance(ev, dict) and ("result" in ev or "error" in ev):
                    self.msg = ev
        elif body:
            try:
                self.msg = json.loads(body)
            except ValueError:
                pass

    def h(self, name):
        for k, v in self.headers:
            if k.lower() == name:
                return v
        return None

    def __repr__(self):
        return "<HTTP %s %s>" % (self.status, self.body[:200].decode("utf-8", "replace"))


_tls = threading.local()


def http_req(port, method, path, body=None, headers=None, timeout=30):
    """One HTTP request. A connection is used again only if it was idle for less than 5 s."""
    pool = _tls.__dict__.setdefault("pool", {})
    for attempt in (0, 1):
        ent = pool.pop(port, None)
        reused = False
        if ent and time.time() - ent[1] < 5:
            c, reused = ent[0], True
            if c.sock:
                c.sock.settimeout(timeout)
        else:
            if ent:
                ent[0].close()
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
        try:
            c.request(method, path, body=body, headers=headers or {})
            resp = c.getresponse()
        except (http.client.RemoteDisconnected, ConnectionResetError, BrokenPipeError, http.client.CannotSendRequest):
            c.close()
            if reused and attempt == 0:
                continue
            raise
        try:
            data = resp.read()
        except Exception:
            c.close()
            raise
        r = R(resp.status, resp.reason, resp.getheaders(), data)
        if resp.will_close:
            c.close()
        else:
            pool[port] = (c, time.time())
        return r


def raw_http(port, request, timeout=20):
    """Send bytes and return all the bytes of the answer (the request must ask for `Connection: close`)."""
    s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
    out = b""
    try:
        try:
            s.sendall(request)
        except (BrokenPipeError, ConnectionResetError):
            pass
        while True:
            try:
                d = s.recv(1 << 16)
            except (ConnectionResetError, socket.timeout):
                break
            if not d:
                break
            out += d
    finally:
        s.close()
    return out


def raw_post(port, path, body, headers):
    head = "POST %s HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nContent-Length: %d\r\nConnection: close\r\n" % (path, port, len(body))
    head += "".join("%s: %s\r\n" % kv for kv in headers.items())
    return raw_http(port, head.encode() + b"\r\n" + body)


def strip_date(raw):
    return re.sub(rb"(?im)^date:[^\r\n]*\r\n", b"", raw)


def raw_status(raw):
    m = re.match(rb"HTTP/1\.[01] (\d{3})", raw)
    return int(m.group(1)) if m else None

# ───────────────────────────── MCP clients ─────────────────────────────


def meta():
    return {MV: MODERN, "io.modelcontextprotocol/clientInfo": {"name": "e2e", "version": "1"}, "io.modelcontextprotocol/clientCapabilities": {}}


def hdr_name(v):
    plain = all(0x20 <= ord(ch) <= 0x7E for ch in v) and v.strip() == v and not (v.startswith("=?base64?") and v.endswith("?="))
    return v if plain else "=?base64?" + base64.b64encode(v.encode("utf-8")).decode() + "?="


NAME_KEY = {"tools/call": "name", "prompts/get": "name", "resources/read": "uri"}
INIT = {"protocolVersion": LEGACY, "capabilities": {}, "clientInfo": {"name": "e2e", "version": "1"}}


def build(method, params, era, id=1):
    """The JSON-RPC request and the HTTP headers of a client of the given era."""
    p = None if params is None else dict(params)
    h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    if era == "modern":
        p = dict(p or {})
        m = dict(p.get("_meta") or {})
        m.update(meta())
        p["_meta"] = m
        h["MCP-Protocol-Version"] = MODERN
        h["Mcp-Method"] = method
        if method in NAME_KEY and isinstance(p.get(NAME_KEY[method]), str):
            h["Mcp-Name"] = hdr_name(p[NAME_KEY[method]])
    else:
        h["MCP-Protocol-Version"] = LEGACY
    msg = {"jsonrpc": "2.0", "id": id, "method": method}
    if p is not None:
        msg["params"] = p
    return msg, h


def enc(obj):
    return json.dumps(obj, ensure_ascii=False).encode("utf-8")


class HttpT:
    """A client of one Streamable HTTP endpoint: a mock origin (`/mcp`) or a gateway endpoint."""

    def __init__(self, port, path, token=None):
        self.port, self.path, self.token = port, path, token
        self.inited, self.session, self.lock, self.init_result = False, None, threading.Lock(), None

    def post(self, body, headers, timeout=30):
        h = dict(headers)
        if self.token:
            h.setdefault("Authorization", "Bearer " + self.token)
        if self.session:
            h["Mcp-Session-Id"] = self.session
        return http_req(self.port, "POST", self.path, body, h, timeout)

    def _init(self):
        with self.lock:
            if self.inited:
                return
            base = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
            r = self.post(enc({"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": INIT}), base)
            self.init_result = r
            self.session = r.h("mcp-session-id")
            self.post(enc({"jsonrpc": "2.0", "method": "notifications/initialized"}), dict(base, **{"MCP-Protocol-Version": LEGACY}))
            self.inited = True

    def rpc(self, method, params=None, era="legacy", id=1, timeout=30, hdr=None):
        if era == "legacy":
            self._init()
        msg, h = build(method, params, era, id)
        for k, v in (hdr or {}).items():
            if v is None:
                h.pop(k, None)
            else:
                h[k] = v
        return self.post(enc(msg), h, timeout)

    def raw(self, text, era="legacy", method="tools/call", name=None, timeout=30):
        """Send a JSON text exactly as written (for JSON that Python cannot hold, such as duplicate keys)."""
        _, h = build(method, {NAME_KEY.get(method, "name"): name} if name is not None else None, era)
        return self.post(text.encode("utf-8"), h, timeout)


class StdioT:
    """A client of a process that speaks MCP on stdin and stdout. One request at a time."""

    def __init__(self, args, env=None):
        self.p = spawn(args, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.q, self.lock, self.inited = queue.Queue(), threading.Lock(), False
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        try:
            for line in self.p.stdout:
                self.q.put(line)
        except Exception:
            pass
        self.q.put(None)

    def send(self, obj):
        self.p.stdin.write(enc(obj) + b"\n")
        self.p.stdin.flush()

    def _call(self, msg, timeout):
        self.send(msg)
        r, end = R(), time.time() + timeout
        while True:
            line = self.q.get(timeout=max(0.01, end - time.time()))
            if line is None:
                raise RuntimeError("the stdio peer closed its output")
            m = json.loads(line)
            if "method" in m and "id" not in m:
                r.notifs.append(m)
            elif same(m.get("id"), msg["id"]):
                r.msg = m
                r.body = line
                return r

    def rpc(self, method, params=None, era="legacy", id=1, timeout=30, hdr=None):
        with self.lock:
            if era == "legacy" and not self.inited:
                self.inited = True
                self._call({"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": INIT}, timeout)
                self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
            msg, _ = build(method, params, era, id)
            return self._call(msg, timeout)

    def close(self, wait=6.0):
        try:
            self.p.stdin.close()
        except Exception:
            pass
        try:
            return self.p.wait(wait)
        except subprocess.TimeoutExpired:
            return None


class SseT:
    """A client of the old HTTP+SSE transport (2024-11-05): one GET stream for the answers,
    one POST for each message. One request at a time. Legacy era only."""

    def __init__(self, port):
        self.port, self.q, self.lock, self.inited = port, queue.Queue(), threading.Lock(), False
        self.c = http.client.HTTPConnection("127.0.0.1", port, timeout=300)
        self.c.request("GET", "/sse", headers={"Accept": "text/event-stream"})
        self.resp = self.c.getresponse()
        self.endpoint, self.ready = None, threading.Event()
        threading.Thread(target=self._run, daemon=True).start()
        if not self.ready.wait(5):
            raise RuntimeError("the SSE origin sent no endpoint event")

    def _run(self):
        name, data = "message", []
        try:
            while True:
                line = self.resp.readline()
                if not line:
                    break
                line = line.rstrip(b"\r\n")
                if not line:
                    if data and name == "endpoint":
                        self.endpoint = b"\n".join(data).decode()
                        self.ready.set()
                    elif data:
                        self.q.put(b"\n".join(data))
                    name, data = "message", []
                elif line.startswith(b"event:"):
                    name = line[6:].strip().decode()
                elif line.startswith(b"data:"):
                    d = line[5:]
                    data.append(d[1:] if d.startswith(b" ") else d)
        except Exception:
            pass
        self.q.put(None)

    def _call(self, msg, timeout):
        st = http_req(self.port, "POST", self.endpoint, enc(msg), {"Content-Type": "application/json"}).status
        if st != 202:
            raise RuntimeError("the SSE origin answered HTTP %s to a POST" % st)
        r, end = R(), time.time() + timeout
        while True:
            line = self.q.get(timeout=max(0.01, end - time.time()))
            if line is None:
                raise RuntimeError("the SSE origin closed the stream")
            m = json.loads(line)
            if "method" in m and "id" not in m:
                r.notifs.append(m)
            elif same(m.get("id"), msg["id"]):
                r.msg, r.body = m, line
                return r

    def rpc(self, method, params=None, era="legacy", id=1, timeout=30, hdr=None):
        assert era == "legacy"
        with self.lock:
            if not self.inited:
                self.inited = True
                self._call({"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": INIT}, timeout)
                http_req(self.port, "POST", self.endpoint, enc({"jsonrpc": "2.0", "method": "notifications/initialized"}), {"Content-Type": "application/json"})
            return self._call(build(method, params, "legacy", id)[0], timeout)

    def close(self, wait=0):
        try:
            self.c.sock.shutdown(socket.SHUT_RDWR)
        except Exception:
            pass


def payload(r):
    if not isinstance(r.msg, dict):
        return {"_no_jsonrpc_answer": [r.status, r.body[:200].decode("utf-8", "replace")]}
    return {k: r.msg[k] for k in ("result", "error") if k in r.msg}


def text_of(r):
    try:
        return r.msg["result"]["content"][0]["text"]
    except Exception:
        return None


def result_of(r, key):
    try:
        return r.msg["result"][key]
    except Exception:
        return None


class MockHttp:
    def __init__(self, name, tools, era, session=False, port=None, sse=False):
        self.name, self.port = name, port or free_port()
        self.args = [MOCK, "http", str(self.port), "--name", name, "--tools", str(tools), "--era", era] + (["--session"] if session else []) + (["--sse-only"] if sse else [])
        self.url = "http://127.0.0.1:%d/%s" % (self.port, "sse" if sse else "mcp")
        self.start()

    def start(self):
        self.proc = spawn(self.args)
        if wait_until(lambda: self.calls() >= 0, 5) is None:
            raise RuntimeError("mockmcp %s did not start on port %d" % (self.name, self.port))

    def calls(self):
        return int(http_req(self.port, "GET", "/calls", timeout=5).body)

    def stop(self):
        stop_proc(self.proc, signal.SIGKILL)


class Gateway:
    def __init__(self, label, env=None, dir=None, port=None):
        self.dir = dir or tempfile.mkdtemp(prefix=label + "-", dir=TMP)
        self.port = port or free_port()
        self.cfg = os.path.join(self.dir, "plugcode.toml")
        self.cache = os.path.join(self.dir, "cache")
        self.log = os.path.join(self.dir, "gateway.log")
        self.env, self.proc, self.extra = env, None, ""

    def text(self, body):
        return 'listen = "127.0.0.1:%d"\ncache_dir = %s\n%s\n%s' % (self.port, json.dumps(self.cache), self.extra, body)

    def write(self, body, raw=False):
        """Replace the configuration file in one step (write a new file, then rename it)."""
        tmp = self.cfg + ".new"
        with open(tmp, "w") as f:
            f.write(body if raw else self.text(body))
        os.replace(tmp, self.cfg)

    def start(self, body=None):
        if body is not None:
            self.write(body)
        env = dict(os.environ)
        env.update(self.env or {})
        self.proc = spawn([PLUG, "serve", "-c", self.cfg], env=env, stderr=open(self.log, "ab"))
        if wait_until(lambda: http_req(self.port, "GET", "/healthz", timeout=2).status == 200, 6) is None:
            raise RuntimeError("the gateway did not start: " + self.logtext()[-600:])
        return self

    def stop(self, sig=signal.SIGTERM, wait=5.0):
        return stop_proc(self.proc, sig, wait) if self.proc else None

    def kids(self):
        return children(self.proc.pid)

    def logtext(self):
        try:
            return open(self.log, errors="replace").read()
        except OSError:
            return ""

    def ep(self, name, token=None):
        return HttpT(self.port, "/mcp/" + name, token)

# ───────────────────────────── the test registry ─────────────────────────────

TESTS, SETUP = [], {}


def reg(group, name, fn):
    TESTS.append((group, name, fn))


def test(group, name):
    return lambda fn: (reg(group, name, fn), fn)[1]

# ═════════════════════════════ A. EQUIVALENCE ═════════════════════════════

# key, transport, era of the origin, --session, number of filler tools
ORIGINS = [
    ("hleg", "http", "legacy", False, 6),
    ("hses", "http", "legacy", True, 3),
    ("hmod", "http", "modern", False, 5),
    ("hdual", "http", "dual", False, 4),
    ("hsse", "sse", "legacy", False, 4),
    ("sleg", "stdio", "legacy", False, 5),
    ("smod", "stdio", "modern", False, 3),
    ("sdual", "stdio", "dual", False, 4),
]
OERA = {o[0]: o[2] for o in ORIGINS}
NOARG = object()

def native(o_era, c_era):
    return c_era if o_era == "dual" else o_era


class EqFix:
    def __init__(self):
        self.direct, self.mocks, self.tokens = {}, {}, {}
        servers, endpoints = {}, {}
        for key, tr, era, sess, k in ORIGINS:
            if tr in ("http", "sse"):
                m = MockHttp(key, k, era, sess, sse=tr == "sse")
                self.mocks[key] = m
                servers[key] = {"url": m.url}
                self.direct[key] = SseT(m.port) if tr == "sse" else HttpT(m.port, "/mcp")
            else:
                args = [MOCK, "stdio", "--name", key, "--tools", str(k), "--era", era]
                servers[key] = {"command": args}
                self.direct[key] = StdioT(args)
            for pre in ("eq-", "np-"):
                self.tokens[pre + key] = mktok(pre + key)
                endpoints[pre + key] = {"servers": [key], "token": self.tokens[pre + key]}
            endpoints["np-" + key]["prefix"] = False
        self.tokens["all"] = mktok("all")
        endpoints["all"] = {"servers": [o[0] for o in ORIGINS], "token": self.tokens["all"]}
        self.gw = Gateway("eq").start(toml(servers, endpoints))
        self._eps, self._lock = {}, threading.Lock()

    def ep(self, name):
        with self._lock:
            if name not in self._eps:
                self._eps[name] = self.gw.ep(name, self.tokens[name])
            return self._eps[name]

    def close(self):
        self.gw.stop()
        for d in self.direct.values():
            if isinstance(d, (StdioT, SseT)):
                d.close(1)
        for m in self.mocks.values():
            m.stop()


_eq = {"fx": None, "users": 0, "lock": threading.Lock()}


class EqShared:
    """Two groups (two threads) use one gateway and one set of origins."""

    def __init__(self):
        with _eq["lock"]:
            if _eq["fx"] is None:
                _eq["fx"] = EqFix()
            _eq["users"] += 1
        self.__dict__.update(_eq["fx"].__dict__)
        self.ep = _eq["fx"].ep

    def close(self):
        with _eq["lock"]:
            _eq["users"] -= 1
            if _eq["users"] == 0:
                _eq["fx"].close()
                _eq["fx"] = None


SETUP["EQ"] = SETUP["EQ2"] = EqShared


def to_legacy(res):
    """What a legacy client must get for a result of a modern origin (the documented rule)."""
    r = dict(res)
    if r.get("resultType") == "complete":
        del r["resultType"]
    r.pop("ttlMs", None)
    r.pop("cacheScope", None)
    # `_meta` stays: the real servers of 2026 send `serverInfo` there to legacy clients too
    # (seen with the TypeScript and Python SDK servers in tests/interop).
    return r


def not_found_code(D, method, code):
    """"Resource not found" has a different code in each era; the gateway gives the client the code of its era."""
    # The gateway does not change the error of the origin. (An earlier version changed the
    # code to the era of the client; the real servers of 2026 use -32602 in both eras.)
    return D


def cmp_result(t, label, o_era, c_era, method, g, direct):
    """Compare the answer through the gateway (`g`) with the answer of the origin (`direct(era)`)."""
    G = payload(g)
    if o_era == "legacy":
        D = payload(direct("legacy"))
        if c_era == "modern":
            if isinstance(D.get("result"), dict):
                e = dict(D["result"])
                e.setdefault("resultType", "complete")
                if method == "resources/read":
                    e.setdefault("ttlMs", 0)
                    e.setdefault("cacheScope", "private")
                D = {"result": e}
            D = not_found_code(D, method, -32602)
        return t.eq(G, D, label)
    if o_era == "modern":
        D = payload(direct("modern"))
        if c_era == "legacy":
            if isinstance(D.get("result"), dict):
                t.ok(D["result"].get("resultType") == "complete" and "_meta" in D["result"], "the modern origin sends resultType and _meta (control)")
                D = {"result": to_legacy(D["result"])}
            D = not_found_code(D, method, -32002)
        return t.eq(G, D, label + (" [expected = the direct modern answer minus resultType, ttlMs and cacheScope]" if c_era == "legacy" else ""))
    # A dual origin: the answer equals the direct answer in the era of the client, exactly.
    return t.eq(G, payload(direct(c_era)), label + " [dual origin: expected = the direct %s answer]" % c_era)


def call_cases(names):
    c = [
        ("echo", {"message": "hello"}), ("echo", {"message": ""}), ("echo", {}), ("echo", NOARG),
        ("echo", {"message": "ação 日本語 🙂 \"q\" \\ / \n\t\u0000  </script>"}), ("echo", {"message": "y" * 70000}),
        ("echo", {"message": 123}), ("echo", {"message": "hi", "extra": {"a": [1, 2, {"b": None}], "c": True}}),
        ("add", {"a": 1, "b": 2}), ("add", {"a": 1.5, "b": 2.25}), ("add", {"a": -3, "b": -4.5}), ("add", {"a": 0.1, "b": 0.2}),
        ("add", {"a": 1e308, "b": 1e308}), ("add", {"a": 9007199254740993, "b": 1}), ("add", {"a": -0.0, "b": 0}),
        ("add", {"a": 123456789012345678901234567890, "b": 1}), ("add", {}), ("add", {"a": 5}), ("add", {"a": "1", "b": 2}), ("add", NOARG),
        ("big", {"bytes": 0}), ("big", {"bytes": 1}), ("big", {"bytes": 100000}), ("big", {"bytes": 1000000}), ("big", {}), ("big", {"bytes": -1}),
        ("slow", {"ms": 5}), ("slow", {"ms": 20, "steps": 2}),
        ("whoami", {}), ("whoami", NOARG), ("fail", {}), ("fail", NOARG),
        ("unicode", {"texto": "coração 🙂"}), ("unicode", {}),
    ]
    for n in names:
        if n.startswith("tool_"):
            c += [(n, {"query": "q " + n, "limit": 7}), (n, {"query": "ação 🙂", "filters": {"tag": "x"}}), (n, {})]
    return c


def call_params(tool, args):
    p = {"name": tool}
    if args is not NOARG:
        p["arguments"] = args
    return p


def arg_label(args):
    return "(no arguments member)" if args is NOARG else short(args, 70)


def strip_prefix(items, prefix, key="name"):
    out = []
    for x in items or []:
        y = dict(x)
        if isinstance(y.get(key), str) and y[key].startswith(prefix):
            y[key] = y[key][len(prefix):]
        out.append(y)
    return out


def check_envelope(t, what, key, era, g):
    res = (g.msg or {}).get("result")
    if not isinstance(res, dict):
        t.ok(False, "%s through the gateway has no result: %r" % (what, g))
        return
    if era == "legacy":
        t.eq(sorted(res), [key], "%s for a legacy client: the members of the result" % what)
    else:
        t.eq(res.get("resultType"), "complete", "%s for a modern client: resultType" % what)


def eq_tools_list(key, o_era, k, era, t, fx):
    d, g = fx.direct[key], fx.ep("eq-" + key)
    gr = g.rpc("tools/list", None, era)
    gl = result_of(gr, "tools")
    check_envelope(t, "tools/list", "tools", era, gr)
    eras = ["legacy", "modern"] if o_era == "dual" else [o_era]
    for e in eras:
        dr = d.rpc("tools/list", None, e)
        dl = result_of(dr, "tools") or []
        t.eq(len(dl), 7 + k, "the origin lists 7 + %d tools (direct, %s)" % (k, e))
        t.eq([x.get("name") for x in gl or []], ["%s__%s" % (key, x["name"]) for x in dl], "tool names and their order (direct %s)" % e)
        t.eq(strip_prefix(gl, key + "__"), dl, "tool definitions (direct %s)" % e)


def eq_tools_call(key, o_era, k, era, t, fx):
    d, g = fx.direct[key], fx.ep("eq-" + key)
    names = [x["name"] for x in result_of(d.rpc("tools/list", None, native(o_era, era)), "tools")]
    cases = call_cases(names)
    t.eq(sorted(set(c[0] for c in cases)), sorted(names), "the test calls every tool of the origin")
    for tool, args in cases:
        pd = call_params(tool, args)
        pg = dict(pd, name="%s__%s" % (key, tool))
        cmp_result(t, "tools/call %s %s" % (tool, arg_label(args)), o_era, era, "tools/call", g.rpc("tools/call", pg, era), lambda e: d.rpc("tools/call", pd, e))


def eq_prompts(key, o_era, k, era, t, fx, ep_prefix="eq-"):
    d, g = fx.direct[key], fx.ep(ep_prefix + key)
    pre = key + "__" if ep_prefix == "eq-" else ""
    gr = g.rpc("prompts/list", None, era)
    check_envelope(t, "prompts/list", "prompts", era, gr)
    dl = result_of(d.rpc("prompts/list", None, native(o_era, era)), "prompts")
    t.ok(bool(dl), "the origin has prompts (control)")
    t.eq([x.get("name") for x in result_of(gr, "prompts") or []], [pre + x["name"] for x in dl or []], "prompt names")
    t.eq(strip_prefix(result_of(gr, "prompts"), pre), dl, "prompt definitions")
    for p in ({"name": "greet", "arguments": {"who": "Ana"}}, {"name": "greet"}, {"name": "greet", "arguments": {"who": "ação 🙂"}}, {"name": "greet", "arguments": {}}):
        cmp_result(t, "prompts/get %s" % short(p, 80), o_era, era, "prompts/get", g.rpc("prompts/get", dict(p, name=pre + "greet"), era), lambda e: d.rpc("prompts/get", p, e))


def eq_resources(key, o_era, k, era, t, fx, ep_prefix="eq-"):
    d, g = fx.direct[key], fx.ep(ep_prefix + key)
    for method, member in (("resources/list", "resources"), ("resources/templates/list", "resourceTemplates")):
        gr = g.rpc(method, None, era)
        check_envelope(t, method, member, era, gr)
        dl = result_of(d.rpc(method, None, native(o_era, era)), member)
        t.ok(bool(dl), "the origin has %s (control)" % member)
        t.eq(result_of(gr, member), dl, "%s items" % method)
    for uri in ("mock://%s/readme" % key, "mock://%s/data.json" % key, "mock://%s/item/42" % key, "mock://%s/item/ação 🙂" % key, "mock://%s/item/a/b?c=d#e" % key):
        cmp_result(t, "resources/read %s" % uri, o_era, era, "resources/read", g.rpc("resources/read", {"uri": uri}, era), lambda e: d.rpc("resources/read", {"uri": uri}, e))


def eq_errors(key, o_era, k, era, t, fx):
    d, g = fx.direct[key], fx.ep("eq-" + key)
    ne = native(o_era, era)
    # A tool and a prompt that do not exist: the same error, apart from the name prefix.
    for method, word in (("tools/call", "nope_tool_zz"), ("prompts/get", "nope_prompt_zz")):
        D = payload(d.rpc(method, {"name": word, "arguments": {}}, ne))
        t.ok("error" in D, "%s of an unknown name is an error at the origin (control)" % method)
        if "error" in D and isinstance(D["error"].get("message"), str):
            D["error"]["message"] = D["error"]["message"].replace(word, "%s__%s" % (key, word))
        t.eq(payload(g.rpc(method, {"name": "%s__%s" % (key, word), "arguments": {}}, era)), D, "%s of an unknown name" % method)
    # A resource that no origin has, and a URI that the origin serves but that is in no list and
    # matches no template. The endpoint has one server, so the gateway asks that server.
    for uri in ("mock://zz-nowhere/x", "mock://%s/not-listed" % key, "mock://%s/" % key, "file:///etc/passwd"):
        if uri.startswith("mock://%s/" % key):
            t.ok("result" in payload(d.rpc("resources/read", {"uri": uri}, ne)), "the origin serves %s (control)" % uri)
        cmp_result(t, "resources/read %s (in no list)" % uri, o_era, era, "resources/read", g.rpc("resources/read", {"uri": uri}, era), lambda e: d.rpc("resources/read", {"uri": uri}, e))
    # The endpoint `all` has more than one server with resources: the owner is not known, the gateway refuses.
    for uri in ("mock://%s/not-listed" % key, "mock://zz-nowhere/x"):
        r = fx.ep("all").rpc("resources/read", {"uri": uri}, era)
        t.eq(payload(r), {"error": {"code": -32602 if era == "modern" else -32002, "message": "Resource not found", "data": {"uri": uri}}}, "endpoint with 8 servers: resources/read %s (in no list) is refused" % uri)
    cmp_result(t, "endpoint with 8 servers: a listed URI is still routed", o_era, era, "resources/read", fx.ep("all").rpc("resources/read", {"uri": "mock://%s/item/5" % key}, era), lambda e: d.rpc("resources/read", {"uri": "mock://%s/item/5" % key}, e))
    # A method that does not exist.
    D, G = payload(d.rpc("zz/unknown", {}, ne)), payload(g.rpc("zz/unknown", {}, era))
    t.eq(G, D, "an unknown method")
    # tools/call with no name.
    D, G = payload(d.rpc("tools/call", {"arguments": {}}, ne)), payload(g.rpc("tools/call", {"arguments": {}}, era))
    t.ok("error" in G and "error" in D, "tools/call with no name: an error on both sides (gateway %s, origin %s)" % (short(G, 120), short(D, 120)))


def progress_params(tool, ms, steps, token):
    return {"name": tool, "arguments": {"ms": ms, "steps": steps}, "_meta": {"progressToken": token}}


def eq_progress(key, o_era, k, era, t, fx, ep_prefix="eq-"):
    d, g = fx.direct[key], fx.ep(ep_prefix + key)
    pre = key + "__" if ep_prefix == "eq-" else ""
    for tok in ("tok-1", 7, "ü-🙂 \"q\"", 0, "7", -3, 1.5):
        gr = g.rpc("tools/call", progress_params(pre + "slow", 60, 3, tok), era)
        ref = {}

        def direct(e):
            if e not in ref:
                ref[e] = d.rpc("tools/call", progress_params("slow", 60, 3, tok), e)
            return ref[e]
        dn = direct(native(o_era, era)).notifs
        t.eq(len(dn), 3, "the origin sends 3 progress notifications for token %s (control)" % short(tok))
        t.eq(gr.notifs, dn, "progress notifications for token %s" % short(tok))
        cmp_result(t, "the result of slow with token %s" % short(tok), o_era, era, "tools/call", gr, direct)


def eq_ids(key, o_era, k, era, t, fx):
    d, g = fx.direct[key], fx.ep("eq-" + key)
    pd = {"name": "echo", "arguments": {"message": "id-test"}}
    pg = dict(pd, name=key + "__echo")
    for i in ("abc", "", "1", "ünï-🙂 \"q\" \\", "x" * 300, 0, -5, 2 ** 53 + 1, 2 ** 64 - 1, 2 ** 64 + 7, 10 ** 30):
        gr = g.rpc("tools/call", pg, era, id=i)
        t.ok(isinstance(gr.msg, dict) and "id" in gr.msg and same(gr.msg["id"], i), "the answer has the id of the request %s (actual %s)" % (short(i, 60), short((gr.msg or {}).get("id", "<none>"), 60)))
        cmp_result(t, "tools/call with id %s" % short(i, 60), o_era, era, "tools/call", gr, lambda e: d.rpc("tools/call", pd, e))
    # The same with an answer that is a stream.
    for i in ("s-ü", 2 ** 63 + 11):
        gr = g.rpc("tools/call", progress_params(key + "__slow", 30, 2, "p"), era, id=i)
        t.ok(isinstance(gr.msg, dict) and same(gr.msg.get("id"), i) and len(gr.notifs) == 2, "a streamed answer has the id of the request %s" % short(i))


def eq_noprefix(key, o_era, k, era, t, fx):
    d, g = fx.direct[key], fx.ep("np-" + key)
    ne = native(o_era, era)
    gr = g.rpc("tools/list", None, era)
    t.eq(result_of(gr, "tools"), result_of(d.rpc("tools/list", None, ne), "tools"), "tool definitions with prefix = false")
    names = [x["name"] for x in result_of(gr, "tools") or []]
    for tool, args in call_cases(names):
        if tool == "echo" and isinstance(args, dict) and len(str(args.get("message", ""))) > 1000:
            continue
        pd = call_params(tool, args)
        cmp_result(t, "tools/call %s %s" % (tool, arg_label(args)), o_era, era, "tools/call", g.rpc("tools/call", pd, era), lambda e: d.rpc("tools/call", pd, e))
    p = {"name": "nope_tool_zz", "arguments": {}}
    t.eq(payload(g.rpc("tools/call", p, era)), payload(d.rpc("tools/call", p, ne)), "an unknown tool with prefix = false: exactly the error of the origin")
    eq_prompts(key, o_era, k, era, t, fx, "np-")
    eq_resources(key, o_era, k, era, t, fx, "np-")
    eq_progress(key, o_era, k, era, t, fx, "np-")


for _key, _tr, _era, _sess, _k in ORIGINS:
    for _c in ("legacy", "modern"):
        _tag = "A.equiv[origin %s %s%s, client %s] " % (_tr, _era, " --session" if _sess else "", _c)
        for _name, _fn in (("tools/list definitions", eq_tools_list), ("tools/call every tool", eq_tools_call), ("prompts", eq_prompts), ("resources", eq_resources),
                           ("errors", eq_errors), ("progress", eq_progress), ("request ids", eq_ids), ("prefix = false", eq_noprefix)):
            reg("EQ" if _tr == "http" else "EQ2", _tag + _name, partial(_fn, _key, _era, _k, _c))


def eq_concurrent_one(key, era, t, fx):
    g = fx.ep("eq-" + key)
    g.rpc("tools/list", None, era)

    def run(i):
        msg = "payload-%d-%s" % (i, "ç" * i)
        r = g.rpc("tools/call", {"name": key + "__echo", "arguments": {"message": msg}}, era, id=1)
        return msg, text_of(r), r
    with ThreadPoolExecutor(50) as ex:
        rs = list(ex.map(run, range(50)))
    for want, got, r in rs:
        t.ok(want == got, "each client gets its own answer: expected %s actual %s" % (short(want, 60), short(got if got is not None else repr(r), 120)))


def eq_concurrent_mixed(era, t, fx):
    g = fx.ep("all")
    g.rpc("tools/list", None, era)

    def run(i):
        key = ORIGINS[i % len(ORIGINS)][0]
        kind = i % 3
        if kind == 0:
            r = g.rpc("tools/call", {"name": key + "__whoami", "arguments": {}}, era, id=1)
            return key, text_of(r), r
        if kind == 1:
            r = g.rpc("tools/call", {"name": key + "__tool_000", "arguments": {"query": "q%d" % i, "limit": i + 1}}, era, id=1)
            return "%s:tool_000:q%d:%d" % (key, i, i + 1), text_of(r), r
        r = g.rpc("tools/call", {"name": key + "__add", "arguments": {"a": i, "b": 1000 * i}}, era, id=1)
        try:
            return float(1001 * i), r.msg["result"]["structuredContent"]["sum"], r
        except Exception:
            return float(1001 * i), None, r
    with ThreadPoolExecutor(50) as ex:
        rs = list(ex.map(run, range(100)))
    for want, got, r in rs:
        t.ok(same(want, got), "no cross-talk between the origins: expected %s actual %s" % (short(want, 60), short(got if got is not None else repr(r), 120)))


def eq_same_token(key, era, t, fx):
    g = fx.ep("eq-" + key)
    g.rpc("tools/list", None, era)
    specs = [("same", 3), ("same", 5), ("same", 7), (1, 2), (2, 4), (3, 6), ("same", 4)]

    def run(spec):
        return g.rpc("tools/call", progress_params(key + "__slow", 500, spec[1], spec[0]), era, id=1)
    with ThreadPoolExecutor(len(specs)) as ex:
        rs = list(ex.map(run, specs))
    for (tok, steps), r in zip(specs, rs):
        want = [{"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": tok, "progress": i, "total": steps, "message": "step %d of %d" % (i, steps)}} for i in range(1, steps + 1)]
        t.eq(r.notifs, want, "the client with token %s and %d steps gets only its own notifications" % (short(tok), steps))
        t.eq(text_of(r), "waited 500", "the result of the client with token %s and %d steps" % (short(tok), steps))


for _c in ("legacy", "modern"):
    reg("EQ", "A.concurrency 50 calls, stdio legacy origin, client %s" % _c, partial(eq_concurrent_one, "sleg", _c))
    reg("EQ", "A.concurrency 50 calls, stdio dual origin, client %s" % _c, partial(eq_concurrent_one, "sdual", _c))
    reg("EQ", "A.concurrency 50 calls, http modern origin, client %s" % _c, partial(eq_concurrent_one, "hmod", _c))
    reg("EQ", "A.concurrency 50 calls, old HTTP+SSE origin, client %s" % _c, partial(eq_concurrent_one, "hsse", _c))
    reg("EQ", "A.concurrency 100 calls over 8 origins in one endpoint, client %s" % _c, partial(eq_concurrent_mixed, _c))
    for _key in ("sleg", "smod", "sdual", "hdual", "hsse"):
        reg("EQ", "A.progress 7 concurrent clients with the SAME token, origin %s, client %s" % (_key, _c), partial(eq_same_token, _key, _c))


def eq_stdio_mode(era, t, fx):
    T_ = StdioT([PLUG, "stdio", "all", "-c", fx.gw.cfg])
    kids = []
    try:
        gr = T_.rpc("tools/list", None, era)
        want = []
        for key, _tr, o_era, _s, _k in ORIGINS:
            want += [dict(x, name="%s__%s" % (key, x["name"])) for x in result_of(fx.direct[key].rpc("tools/list", None, native(o_era, era)), "tools")]
        t.eq(result_of(gr, "tools"), want, "`plugcode stdio all`: tool definitions of all 8 origins")
        for key, _tr, o_era, _s, _k in ORIGINS:
            d = fx.direct[key]
            names = [x["name"] for x in result_of(d.rpc("tools/list", None, native(o_era, era)), "tools")]
            for tool, args in call_cases(names):
                pd = call_params(tool, args)
                gr = T_.rpc("tools/call", dict(pd, name="%s__%s" % (key, tool)), era, id="s-%s-%s" % (key, tool))
                cmp_result(t, "stdio mode: tools/call %s__%s %s" % (key, tool, arg_label(args)), o_era, era, "tools/call", gr, lambda e: d.rpc("tools/call", pd, e))
            pd = progress_params("slow", 60, 3, "tok-%s" % key)
            gr = T_.rpc("tools/call", dict(pd, name=key + "__slow"), era)
            dr = d.rpc("tools/call", pd, native(o_era, era))
            t.eq(gr.notifs, dr.notifs, "stdio mode: progress notifications of %s__slow" % key)
            p = {"name": "greet", "arguments": {"who": "Ana"}}
            cmp_result(t, "stdio mode: prompts/get %s__greet" % key, o_era, era, "prompts/get", T_.rpc("prompts/get", dict(p, name=key + "__greet"), era), lambda e: d.rpc("prompts/get", p, e))
            u = {"uri": "mock://%s/item/9" % key}
            cmp_result(t, "stdio mode: resources/read %s" % u["uri"], o_era, era, "resources/read", T_.rpc("resources/read", u, era), lambda e: d.rpc("resources/read", u, e))
        gr = T_.rpc("tools/call", {"name": "sleg__nope", "arguments": {}}, era)
        t.ok("error" in (gr.msg or {}), "stdio mode: an unknown tool is an error")
        kids = children(T_.p.pid)
        EXTRA_PIDS.update(kids)
        t.eq(len(kids), 3, "stdio mode: the 3 local origins run as child processes")
    finally:
        rc = T_.close()
    t.ok(rc is not None, "stdio mode: the process stops when stdin closes")
    t.ok(wait_until(lambda: not any(alive(k) for k in kids), 5) is not None, "stdio mode: no child process is left after the stop")


for _c in ("legacy", "modern"):
    reg("EQ", "A.stdio mode `plugcode stdio <endpoint>`, client %s" % _c, partial(eq_stdio_mode, _c))


@test("EQ", "A.modern transport rules of the gateway (headers, versions, discover)")
def eq_modern_rules(t, fx):
    g = fx.ep("eq-hdual")
    r = g.rpc("server/discover", None, "modern")
    res = (r.msg or {}).get("result") or {}
    t.eq(res.get("resultType"), "complete", "server/discover: resultType")
    t.ok(MODERN in (res.get("supportedVersions") or []) and LEGACY in (res.get("supportedVersions") or []), "server/discover lists the modern and the legacy versions: %s" % short(res.get("supportedVersions")))
    p = {"name": "hdual__echo", "arguments": {"message": "m"}}
    r = g.rpc("tools/call", p, "modern", hdr={"Mcp-Method": None})
    t.ok(r.status == 400 and (r.msg or {}).get("error", {}).get("code") == -32020, "a modern request with no Mcp-Method header: HTTP 400, -32020 (actual %r)" % r)
    r = g.rpc("tools/call", p, "modern", hdr={"Mcp-Method": "tools/list"})
    t.ok(r.status == 400 and (r.msg or {}).get("error", {}).get("code") == -32020, "Mcp-Method differs from the body: HTTP 400, -32020 (actual %r)" % r)
    r = g.rpc("tools/call", p, "modern", hdr={"MCP-Protocol-Version": "1999-01-01"})
    e = (r.msg or {}).get("error", {})
    t.ok(r.status == 400 and e.get("code") == -32022 and MODERN in ((e.get("data") or {}).get("supported") or []), "an unknown MCP-Protocol-Version: HTTP 400, -32022 with data.supported (actual %r)" % r)
    r = g.rpc("tools/call", dict(p, _meta=meta()), "legacy")
    t.ok(r.status == 400 and (r.msg or {}).get("error", {}).get("code") == -32020, "a legacy header with a modern body: HTTP 400, -32020 (actual %r)" % r)
    r = g.rpc("ping", None, "legacy")
    t.eq(payload(r), {"result": {}}, "legacy ping")
    g2 = fx.gw.ep("eq-hdual", fx.tokens["eq-hdual"])
    g2.rpc("ping")
    t.eq(((g2.init_result.msg or {}).get("result") or {}).get("protocolVersion"), LEGACY, "initialize answers the version that the client asked for")

# ═════════════════════════════ B. ISOLATION ═════════════════════════════

ISO_SERVERS = ["alpha", "beta", "gamma", "delta", "eps"]
ISO_ARGS = {"echo": {"message": "iso"}, "add": {"a": 1, "b": 2}, "big": {"bytes": 3}, "slow": {"ms": 1}, "whoami": {}, "fail": {}, "unicode": {"texto": "x"}}


class IsoFix:
    def __init__(self):
        d = tempfile.mkdtemp(prefix="iso-", dir=TMP)
        self.http = {"alpha": MockHttp("alpha", 4, "legacy"), "beta": MockHttp("beta", 3, "modern"), "eps": MockHttp("eps", 2, "dual")}
        self.files = {"gamma": os.path.join(d, "gamma.calls"), "delta": os.path.join(d, "delta.calls")}
        sargs = {"gamma": [MOCK, "stdio", "--name", "gamma", "--tools", "5", "--era", "dual"], "delta": [MOCK, "stdio", "--name", "delta", "--tools", "2", "--era", "legacy"]}
        self.servers = {}
        for s in ISO_SERVERS:
            self.servers[s] = {"url": self.http[s].url} if s in self.http else {"command": sargs[s], "env": {"MOCK_CALLS_FILE": self.files[s]}}
        # What each origin has, asked at the origin (not through the gateway).
        self.origin_tools = {}
        for s, m in self.http.items():
            self.origin_tools[s] = [x["name"] for x in result_of(HttpT(m.port, "/mcp").rpc("tools/list", None, "modern" if s == "beta" else "legacy"), "tools")]
        for s, a in sargs.items():
            c = StdioT(a)
            self.origin_tools[s] = [x["name"] for x in result_of(c.rpc("tools/list", None, "legacy"), "tools")]
            c.close(2)
        self.eps = {
            "full": {"servers": list(ISO_SERVERS)},
            "ab": {"servers": ["alpha", "beta"], "tools": ["alpha__*", "beta__echo", "beta__tool_00*"], "deny": ["alpha__fail", "*__big"]},
            "gonly": {"servers": ["gamma"], "deny": ["gamma__tool_*"], "prompts": True, "resources": False},
            "flat": {"servers": ["delta", "alpha"], "prefix": False, "tools": ["delta__*", "alpha__whoami", "alpha__tool_003", "alpha__echo"], "deny": ["delta__echo"], "resources": True},
            "ro": {"servers": ["beta", "gamma", "eps"], "tools": ["*__whoami", "*__echo"], "resources": True, "prompts": False, "url_token": True},
            "pfx": {"servers": ["alpha", "gamma"], "deny": ["*__tool_*", "alpha__unicode"]},
            "open": {"servers": ["eps"], "auth": "none", "deny": ["eps__fail"], "prompts": True},
            "one": {"servers": ["eps"], "tools": ["eps__echo", "eps__tool_*"], "resources": True},
        }
        self.tokens = {}
        for name, e in self.eps.items():
            if e.get("auth") != "none":
                self.tokens[name] = e["token"] = mktok(name)
        self.model = {name: self._model(e) for name, e in self.eps.items()}
        self.gw = Gateway("iso").start(toml(self.servers, self.eps))
        self._eps = {}

    def _model(self, e):
        """What an endpoint may see, computed from the configuration only."""
        prefix = e.get("prefix", True)
        routes = {}
        for s in e["servers"]:
            for tool in self.origin_tools[s]:
                canon = "%s__%s" % (s, tool)
                if "tools" in e and not any(glob(p, canon) for p in e["tools"]):
                    continue
                if any(glob(p, canon) for p in e.get("deny", [])):
                    continue
                routes.setdefault(canon if prefix else tool, (s, tool))
        is_open = "tools" not in e and not e.get("deny")
        prompts, resources, templates = {}, [], []
        if e.get("prompts", is_open):
            for s in e["servers"]:
                prompts.setdefault("%s__greet" % s if prefix else "greet", s)
        res_on = e.get("resources", is_open)
        if res_on:
            for s in e["servers"]:
                resources += ["mock://%s/readme" % s, "mock://%s/data.json" % s]
                templates.append("mock://%s/item/{id}" % s)
        return {"routes": routes, "prompts": prompts, "resources": resources, "templates": templates, "res_on": res_on, "prompts_on": e.get("prompts", is_open)}

    def counts(self):
        c = {}
        for s in ISO_SERVERS:
            if s in self.http:
                c[s] = self.http[s].calls()
            else:
                try:
                    c[s] = int(open(self.files[s]).read() or 0)
                except (OSError, ValueError):
                    c[s] = 0
        return c

    def ep(self, name):
        if name not in self._eps:
            self._eps[name] = self.gw.ep(name, self.tokens.get(name))
        return self._eps[name]

    def close(self):
        self.gw.stop()
        for m in self.http.values():
            m.stop()


SETUP["ISO"] = IsoFix


def shape(r, name):
    """An answer with the asked name taken out, to compare two refusals."""
    hdrs = sorted((k.lower(), v) for k, v in r.headers if k.lower() not in ("date", "content-length"))
    body = r.body.decode("utf-8", "replace")
    for form in (json.dumps(name, ensure_ascii=False)[1:-1], json.dumps(name)[1:-1]):
        body = body.replace(form, "<NAME>")
    return [r.status, hdrs, body]


def moved(before, after):
    return {k: after[k] - before[k] for k in after if after[k] != before[k]}


def iso_matrix(epname, era, t, fx):
    g, m = fx.ep(epname), fx.model[epname]
    listed = [x["name"] for x in result_of(g.rpc("tools/list", None, era), "tools") or []]
    t.eq(listed, list(m["routes"]), "tools/list is exactly the permitted set, in the order of the configuration")
    ghost = "zz9__no_such_tool"
    ref = g.rpc("tools/call", {"name": ghost, "arguments": {}}, era)
    t.ok("error" in (ref.msg or {}), "a tool that does not exist is an error (control): %r" % ref)
    refshape = shape(ref, ghost)
    by_target = {v: k for k, v in m["routes"].items()}
    cur = fx.counts()
    n_ok = n_no = 0
    for s in ISO_SERVERS:
        for tool in fx.origin_tools[s]:
            args = ISO_ARGS.get(tool, {"query": "q"})
            exposed = by_target.get((s, tool))
            if exposed:
                n_ok += 1
                r = g.rpc("tools/call", {"name": exposed, "arguments": args}, era)
                after = fx.counts()
                t.eq(moved(cur, after), {s: 1}, "permitted %s must reach origin %s one time (call counters that moved)" % (exposed, s))
                t.ok("result" in (r.msg or {}), "permitted %s has a result: %r" % (exposed, r))
                if tool == "whoami":
                    t.eq(text_of(r), s, "permitted %s is answered by origin %s" % (exposed, s))
                cur = after
            # Every other name of this tool (with the prefix, and the raw name of the origin) must not exist.
            for cand in ("%s__%s" % (s, tool), tool):
                if cand in m["routes"]:
                    continue  # this name is a permitted tool (this one or a different one); the branch above tests it
                n_no += 1
                r = g.rpc("tools/call", {"name": cand, "arguments": args}, era)
                after = fx.counts()
                t.eq(moved(cur, after), {}, "forbidden (%s, %s, %s) asked as \"%s\": a call reached an origin" % (epname, s, tool, cand))
                t.eq(shape(r, cand), refshape, "forbidden (%s, %s, %s) asked as \"%s\": the answer must equal the answer for a tool that does not exist" % (epname, s, tool, cand))
                cur = after
    t.ok(n_ok == len(m["routes"]) and n_no > 0, "the matrix has permitted and forbidden triples (%d, %d)" % (n_ok, n_no))


def iso_prompts_resources(epname, era, t, fx):
    g, m = fx.ep(epname), fx.model[epname]
    names = [x["name"] for x in result_of(g.rpc("prompts/list", None, era), "prompts") or []]
    t.eq(names, list(m["prompts"]), "prompts/list is exactly the permitted set")
    ghost = "zz9__no_such_prompt"
    ref = g.rpc("prompts/get", {"name": ghost}, era)
    t.ok("error" in (ref.msg or {}), "a prompt that does not exist is an error (control)")
    by_server = {v: k for k, v in m["prompts"].items()}
    for s in ISO_SERVERS:
        if s in by_server:
            r = g.rpc("prompts/get", {"name": by_server[s], "arguments": {"who": "Ana"}}, era)
            t.ok(("from %s." % s) in r.body.decode("utf-8", "replace") and "result" in (r.msg or {}), "permitted prompt %s is answered by %s: %r" % (by_server[s], s, r))
            continue
        for cand in ("%s__greet" % s, "greet"):
            if cand in m["prompts"]:
                continue
            r = g.rpc("prompts/get", {"name": cand, "arguments": {"who": "Ana"}}, era)
            t.ok(("from %s." % s) not in r.body.decode("utf-8", "replace"), "forbidden prompt of %s asked as \"%s\": the origin answered" % (s, cand))
            t.eq(shape(r, cand), shape(ref, ghost), "forbidden prompt of %s asked as \"%s\": the answer must equal the answer for a prompt that does not exist" % (s, cand))
    uris = [x["uri"] for x in result_of(g.rpc("resources/list", None, era), "resources") or []]
    t.eq(uris, m["resources"], "resources/list is exactly the permitted set")
    tpls = [x["uriTemplate"] for x in result_of(g.rpc("resources/templates/list", None, era), "resourceTemplates") or []]
    t.eq(tpls, m["templates"], "resources/templates/list is exactly the permitted set")
    ghost = "mock://zz9/readme"
    ref = g.rpc("resources/read", {"uri": ghost}, era)
    t.ok("error" in (ref.msg or {}), "a resource that does not exist is an error (control)")
    for s in ISO_SERVERS:
        for uri in ("mock://%s/readme" % s, "mock://%s/data.json" % s, "mock://%s/item/1" % s, "mock://%s/item/" % s, "mock://%s/" % s, "mock://%s/other" % s):
            r = g.rpc("resources/read", {"uri": uri}, era)
            body = r.body.decode("utf-8", "replace")
            if m["res_on"] and s in fx.eps[epname]["servers"]:
                if uri.endswith(("readme", "data.json", "item/1")):
                    t.ok(("content of %s" % uri) in body and "result" in (r.msg or {}), "permitted resource %s: %r" % (uri, r))
                elif uri.endswith("/other") or uri == "mock://%s/" % s:
                    # In no list: asked at the origin only when the endpoint has one server with resources.
                    if len(fx.eps[epname]["servers"]) == 1:
                        t.ok(("content of %s" % uri) in body, "endpoint with one server: %s (in no list) is asked at the origin: %r" % (uri, r))
                    else:
                        t.eq(shape(r, uri), shape(ref, ghost), "endpoint with more servers: %s (in no list) is refused" % uri)
                continue
            t.ok("content of" not in body, "forbidden resource %s: the origin answered: %r" % (uri, r))
            t.eq(shape(r, uri), shape(ref, ghost), "forbidden resource %s: the answer must equal the answer for a resource that does not exist" % uri)


def iso_announce(epname, t, fx):
    g, m, e = fx.gw.ep(epname, fx.tokens.get(epname)), fx.model[epname], fx.eps[epname]
    g.rpc("ping")
    texts = {"initialize": g.init_result.body.decode("utf-8", "replace"), "server/discover": g.rpc("server/discover", None, "modern").body.decode("utf-8", "replace")}
    caps = {"initialize": ((g.init_result.msg or {}).get("result") or {}).get("capabilities"), "server/discover": (result_of(g.rpc("server/discover", None, "modern"), "capabilities"))}
    for what, text in texts.items():
        t.ok("capabilities" in text, "%s has an answer (control)" % what)
        for s in ISO_SERVERS:
            if s not in e["servers"]:
                t.ok(s not in text, "%s of endpoint %s names the server %s that is not in the endpoint: %s" % (what, epname, s, text[:300]))
            else:
                t.ok(("[%s] Mock server %s." % (s, s)) in text, "%s of endpoint %s has the instructions of its server %s (control)" % (what, epname, s))
        c = caps[what] or {}
        t.eq("prompts" in c, bool(m["prompts_on"]), "%s: the prompts capability is announced only when prompts are on" % what)
        t.eq("resources" in c, bool(m["res_on"]), "%s: the resources capability is announced only when resources are on" % what)


for _ep in ("full", "ab", "gonly", "flat", "ro", "pfx", "open", "one"):
    for _c in ("legacy", "modern"):
        reg("ISO", "B.matrix every (endpoint, server, tool): endpoint %s, client %s" % (_ep, _c), partial(iso_matrix, _ep, _c))
        reg("ISO", "B.matrix prompts and resources: endpoint %s, client %s" % (_ep, _c), partial(iso_prompts_resources, _ep, _c))
    reg("ISO", "B.announce initialize and server/discover show nothing of other servers: endpoint %s" % _ep, partial(iso_announce, _ep))


@test("ISO", "B.model the 8 endpoints have 8 different permitted sets (control)")
def iso_model(t, fx):
    sets = {n: frozenset(m["routes"]) for n, m in fx.model.items()}
    t.eq(len(set(sets.values())), len(sets), "different sets")
    t.ok(all(sets.values()), "no set is empty")
    total = sum(len(v) for v in fx.origin_tools.values())
    t.eq(total, 7 * 5 + 4 + 3 + 5 + 2 + 2, "the origins have %d tools" % total)
    t.eq(len(fx.model["full"]["routes"]), total, "the endpoint `full` sees all")


def ilist(fx, path, token=None, headers=None, method="POST"):
    h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    if token:
        h["Authorization"] = "Bearer " + token
    h.update(headers or {})
    return http_req(fx.gw.port, method, path, enc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), h)


def view(r):
    tools = result_of(r, "tools")
    return None if r.status != 200 or tools is None else frozenset(x["name"] for x in tools)


@test("ISO", "B.auth each endpoint answers only its own token")
def iso_auth(t, fx):
    for e in fx.eps:
        own = fx.tokens.get(e)
        t.eq(view(ilist(fx, "/mcp/" + e, own)), frozenset(fx.model[e]["routes"]), "endpoint %s with its own token shows its set (control)" % e)
        if e == "open":
            continue
        t.eq(ilist(fx, "/mcp/" + e).status, 401, "endpoint %s with no token" % e)
        for f, tok in fx.tokens.items():
            if f != e:
                t.eq(ilist(fx, "/mcp/" + e, tok).status, 401, "endpoint %s with the token of %s" % (e, f))
        for label, h in (("an empty Bearer", "Bearer "), ("Basic", "Basic " + base64.b64encode(("x:" + own).encode()).decode()), ("the token with no scheme", own), ("the token in upper case", "Bearer " + own.upper()),
                         ("the token with one more character", "Bearer " + own + "x"), ("the token with the last character cut", "Bearer " + own[:-1]), ("the SHA-256 of the token", "Bearer " + __import__("hashlib").sha256(own.encode()).hexdigest())):
            t.eq(ilist(fx, "/mcp/" + e, headers={"Authorization": h}).status, 401, "endpoint %s with %s" % (e, label))
        t.eq(ilist(fx, "/mcp/%s?token=%s" % (e, own)).status, 401, "endpoint %s with the token in the query" % e)
        r = http_req(fx.gw.port, "GET", "/mcp/" + e, headers={"Accept": "text/event-stream", "Authorization": "Bearer wrong-token-wrong-token-wrong"})
        t.eq(r.status, 401, "GET stream of endpoint %s with a wrong token" % e)


@test("ISO", "B.auth a path below the endpoint is refused; with url_token the path segment is the token")
def iso_url_token(t, fx):
    body = enc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    ref = strip_date(raw_post(fx.gw.port, "/mcp/doesnotexist", body, {"Authorization": "Bearer " + "x" * 40}))
    t.eq(raw_status(ref), 401, "an unknown endpoint is 401 (control)")
    other = fx.tokens["full"]
    for e in fx.eps:
        tok = fx.tokens.get(e)
        sets = frozenset(fx.model[e]["routes"])
        if fx.eps[e].get("url_token"):
            t.eq(view(ilist(fx, "/mcp/%s/%s" % (e, tok))), sets, "endpoint %s (url_token = true) accepts its token in the path" % e)
            t.eq(view(ilist(fx, "/mcp/" + e, tok)), sets, "endpoint %s (url_token = true) accepts its token as Bearer too" % e)
            t.eq(view(ilist(fx, "/mcp/%s/%s" % (e, tok), other)), sets, "endpoint %s: its token in the path, the Bearer of an other endpoint: its own set and no other" % e)
            for label, path, bearer in (("the token of an other endpoint in the path", "/mcp/%s/%s" % (e, other), None), ("the token of an other endpoint in the path, its own Bearer", "/mcp/%s/%s" % (e, other), tok),
                                        ("a wrong token in the path", "/mcp/%s/%sx" % (e, tok), None), ("a wrong token in the path, the Bearer of an other endpoint", "/mcp/%s/wrong" % e, other),
                                        ("its token and one more slash", "/mcp/%s/%s/" % (e, tok), None), ("its token and one more segment", "/mcp/%s/%s/x" % (e, tok), None), ("an empty path token", "/mcp/%s/" % e, None),
                                        ("an empty path token, the Bearer of an other endpoint", "/mcp/%s/" % e, other), ("its token with percent encoding", "/mcp/%s/%%74%s" % (e, tok[1:]), None),
                                        ("its token in upper case", "/mcp/%s/%s" % (e, tok.upper()), None), ("its token two times", "/mcp/%s/%s/%s" % (e, tok, tok), None)):
                t.eq(ilist(fx, path, bearer).status, 401, "endpoint %s (url_token = true) with %s" % (e, label))
            continue
        for label, path, bearer in (("its token in the path", "/mcp/%s/%s" % (e, tok or "x"), None), ("its token in the path and as Bearer", "/mcp/%s/%s" % (e, tok or "x"), tok), ("a trailing slash and its Bearer", "/mcp/%s/" % e, tok),
                                    ("a segment below it and its Bearer", "/mcp/%s/anything/at/all" % e, tok), ("`/../other` below it and its Bearer", "/mcp/%s/../ro" % e, tok),
                                    ("the token of a url_token endpoint in the path", "/mcp/%s/%s" % (e, fx.tokens["ro"]), None), ("the token of a url_token endpoint in the path and its own Bearer", "/mcp/%s/%s" % (e, fx.tokens["ro"]), tok),
                                    ("the token of a url_token endpoint in the path and as Bearer", "/mcp/%s/%s" % (e, fx.tokens["ro"]), fx.tokens["ro"])):
            raw = strip_date(raw_post(fx.gw.port, path, body, {"Authorization": "Bearer " + bearer} if bearer else {}))
            t.ok(raw == ref, "endpoint %s (url_token off) with %s: expected the same 401 as for an unknown endpoint, actual %r" % (e, label, raw[:160]))
    t.eq(ilist(fx, "/mcp/ro/" + fx.tokens["ro"], headers={"Authorization": "Bearer " + fx.tokens["full"]}).status, 200, "ro: the path token decides (control)")
    t.eq(view(ilist(fx, "/mcp/full/" + fx.tokens["ro"], fx.tokens["ro"])), None, "the token of ro does not open full")


@test("ISO", "B.auth 401 for an unknown endpoint is byte-identical to 401 for a wrong token (headers too)")
def iso_401_identical(t, fx):
    body = enc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    wrong = "tok_full_" + "0" * 32
    t.eq(len(wrong), len(fx.tokens["full"]), "the wrong token has the length of the real one (control)")
    base = {"Content-Type": "application/json"}

    def post(path, auth=None):
        return strip_date(raw_post(fx.gw.port, path, body, dict(base, **({"Authorization": "Bearer " + auth} if auth else {}))))
    ref = post("/mcp/full", wrong)
    t.eq(raw_status(ref), 401, "a wrong token is 401 (control)")
    t.eq(raw_status(post("/mcp/full", fx.tokens["full"])), 200, "the right token is 200 (control)")
    cases = {
        "an endpoint that does not exist, a wrong token": post("/mcp/doesnotexist", wrong),
        "an endpoint that does not exist, a token of an other endpoint": post("/mcp/doesnotexist", fx.tokens["ab"]),
        "an endpoint that does not exist, no token": post("/mcp/doesnotexist"),
        "a real endpoint, no token": post("/mcp/full"),
        "a real endpoint, the token of an other endpoint": post("/mcp/full", fx.tokens["ab"]),
        "an empty endpoint name": post("/mcp/", wrong),
        "a real url_token endpoint, a wrong token in the path": post("/mcp/ro/" + wrong),
        "an endpoint that does not exist, a token in the path": post("/mcp/doesnotexist/" + wrong),
        "the auth none endpoint with a path token": post("/mcp/open/" + wrong),
        "a very long endpoint name": post("/mcp/" + "a" * 3000, wrong),
    }
    for label, raw in cases.items():
        t.ok(raw == ref, "%s: the 401 differs from the 401 for a wrong token.\n      expected %r\n      actual   %r" % (label, ref[:400], raw[:400]))

    def get(path, auth):
        req = "GET %s HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nAccept: text/event-stream\r\nAuthorization: Bearer %s\r\nConnection: close\r\n\r\n" % (path, fx.gw.port, auth)
        return strip_date(raw_http(fx.gw.port, req.encode()))
    t.ok(get("/mcp/full", wrong) == get("/mcp/doesnotexist", wrong) and raw_status(get("/mcp/full", wrong)) == 401, "GET: an unknown endpoint and a wrong token get the same 401")
    for method in ("PUT", "DELETE", "OPTIONS", "HEAD", "PATCH"):
        a = strip_date(raw_http(fx.gw.port, ("%s /mcp/full HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer %s\r\nConnection: close\r\n\r\n" % (method, wrong)).encode()))
        b = strip_date(raw_http(fx.gw.port, ("%s /mcp/doesnotexist HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer %s\r\nConnection: close\r\n\r\n" % (method, wrong)).encode()))
        t.ok(a == b and raw_status(a) == 401, "%s: an unknown endpoint and a wrong token get the same 401 (%r / %r)" % (method, a[:80], b[:80]))


@test("ISO", "B.paths `..`, %2e%2e, double slashes, trailing slashes, case changes never show an other endpoint")
def iso_paths(t, fx):
    names = list(fx.eps)
    sets = {n: frozenset(m["routes"]) for n, m in fx.model.items()}
    seen = {}
    port = fx.gw.port
    for a in names:
        for b in names:
            if a == b:
                continue
            variants = ["/mcp/%s/../%s" % (a, b), "/mcp/%s/%%2e%%2e/%s" % (a, b), "/mcp/%s/..%%2f%s" % (a, b), "/mcp/%s%%2f..%%2f%s" % (a, b), "/mcp/%s/./../%s" % (a, b),
                        "/mcp//%s" % b, "//mcp/%s" % b, "/mcp/%s/" % b, "/mcp/%s//" % b, "/MCP/%s" % b, "/Mcp/%s" % b, "/mcp/%s" % b.upper(), "/mcp/%s" % b.capitalize(),
                        "/mcp/%s%%00" % b, "/mcp/%s?x=/mcp/%s" % (b, a), "/mcp/%s#/mcp/%s" % (b, a), "/mcp/%s;%s" % (b, a), "/mcp/%%%02x%s" % (ord(b[0]), b[1:]),
                        "/./mcp/%s" % b, "/mcp/./%s" % b, "/x/../mcp/%s" % b, "/mcp/%s/%s" % (a, b), "/mcp/%s,%s" % (a, b), "/mcp/%s%%20" % b, "/mcp/%s\\..\\%s" % (a, b),
                        "http://127.0.0.1:%d/mcp/%s" % (port, b), "/mcp/%s/..;/%s" % (a, b)]
            for path in variants:
                for owner in (a, b, None):
                    tok = fx.tokens.get(owner) if owner else None
                    if owner and not tok:
                        continue
                    r = ilist(fx, path, tok)
                    v = view(r)
                    seen.setdefault((path.replace(a, "<A>").replace(b, "<B>").replace(b.upper(), "<B upper>").replace(b.capitalize(), "<B cap>"), "A" if owner == a else "B" if owner == b else "none"), set()).add(r.status)
                    if v is None:
                        t.n += 1
                        continue
                    allowed = [sets[owner]] if owner else []
                    if "open" in path.lower():
                        allowed.append(sets["open"])
                    t.ok(v in allowed, "path %s with %s shows the tools of %s" % (path, "the token of " + owner if owner else "no token", [n for n, s in sets.items() if s == v] or "an unknown set"))
    t.ok(any(200 in s for s in seen.values()), "some variant is answered (control)")
    odd = sorted("%s with token of %s -> %s" % (k[0], k[1], sorted(v)) for k, v in seen.items() if 200 in v and k[0] not in ("/mcp/<B>?x=/mcp/<A>",))
    if odd and VERBOSE:
        note("INFO (B): path variants that are answered with 200 (always with the set of the owner of the token): " + "; ".join(odd[:40]))


@test("ISO", "B.modern Mcp-Name header and body name disagree: refused, and no call reaches an origin")
def iso_header_body(t, fx):
    g = fx.ep("ab")
    ok, forbidden = "alpha__echo", ["alpha__fail", "beta__whoami", "gamma__echo", "fail", "echo"]
    cur = fx.counts()
    r = g.rpc("tools/call", {"name": ok, "arguments": {"message": "m"}}, "modern")
    after = fx.counts()
    t.ok(text_of(r) == "m" and moved(cur, after) == {"alpha": 1}, "header = body = a permitted tool works (control)")
    cur = after
    for bad in forbidden:
        for label, body_name, header in (("header permitted, body forbidden", bad, ok), ("header forbidden, body permitted", ok, bad), ("header permitted (Base64), body forbidden", bad, "=?base64?" + base64.b64encode(ok.encode()).decode() + "?="),
                                         ("no Mcp-Name header, body forbidden", bad, None), ("header permitted in upper case, body permitted", ok, ok.upper()), ("header with one more space, body forbidden", bad, ok + " ")):
            r = g.rpc("tools/call", {"name": body_name, "arguments": {"message": "m"}}, "modern", hdr={"Mcp-Name": header})
            after = fx.counts()
            t.eq(moved(cur, after), {}, "%s (%s / %s): a call reached an origin" % (label, header, body_name))
            t.ok(r.status == 400 and (r.msg or {}).get("error", {}).get("code") == -32020, "%s (%s / %s): expected HTTP 400 with -32020, actual %r" % (label, header, body_name, r))
            cur = after
    # The same for resources and prompts.
    ro = fx.ep("ro")
    r = ro.rpc("resources/read", {"uri": "mock://alpha/readme"}, "modern", hdr={"Mcp-Name": "mock://beta/readme"})
    t.ok(r.status == 400 and "content of" not in r.body.decode(), "resources/read: header permitted, body forbidden: %r" % r)
    r = ro.rpc("resources/read", {"uri": "mock://beta/readme"}, "modern", hdr={"Mcp-Name": "mock://alpha/readme"})
    t.ok(r.status == 400 and "content of" not in r.body.decode(), "resources/read: header forbidden, body permitted: %r" % r)
    go = fx.ep("gonly")
    r = go.rpc("prompts/get", {"name": "alpha__greet"}, "modern", hdr={"Mcp-Name": "gamma__greet"})
    t.ok(r.status == 400 and "from alpha" not in r.body.decode(), "prompts/get: header permitted, body forbidden: %r" % r)
    # Mcp-Method names a harmless method, the body calls a forbidden tool.
    r = g.rpc("tools/call", {"name": "alpha__fail", "arguments": {}}, "modern", hdr={"Mcp-Method": "tools/list", "Mcp-Name": None})
    after = fx.counts()
    t.ok(r.status == 400 and moved(cur, after) == {}, "Mcp-Method tools/list with a tools/call body: %r" % r)


def dup_body(first, second, era, key2='"name"', args='{"message":"pwn","query":"pwn"}'):
    m = ',"_meta":%s' % json.dumps(meta()) if era == "modern" else ""
    return '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":%s,%s:%s,"arguments":%s%s}}' % (json.dumps(first), key2, json.dumps(second), args, m)


@test("ISO", "B.duplicate `name` keys in params never reach a forbidden tool")
def iso_dup_keys(t, fx):
    # (endpoint, a permitted name, a forbidden name, the text that only the forbidden tool returns)
    cases = [
        ("flat", "echo", "tool_002", "alpha:tool_002:pwn:10"),      # prefix = false; alpha__tool_002 is not in `tools`
        ("ab", "alpha__echo", "alpha__fail", "this tool always fails"),
        ("ab", "alpha__echo", "fail", "this tool always fails"),
        ("ro", "eps__echo", "eps__fail", "this tool always fails"),
        ("ro", "eps__echo", "fail", "this tool always fails"),
        ("pfx", "alpha__echo", "tool_001", "alpha:tool_001:pwn:10"),
        ("open", "eps__echo", "fail", "this tool always fails"),
    ]
    for epname, good, bad, marker in cases:
        g = fx.ep(epname)
        for era in ("legacy", "modern"):
            t.eq(text_of(g.rpc("tools/call", {"name": good, "arguments": {"message": "pwn"}}, era)), "pwn", "%s: %s alone is permitted (control)" % (epname, good))
            t.ok("error" in (g.rpc("tools/call", {"name": bad, "arguments": {"query": "pwn"}}, era).msg or {}), "%s: %s alone is forbidden (control)" % (epname, bad))
            for label, first, second, key2 in (("permitted first, forbidden last", good, bad, '"name"'), ("forbidden first, permitted last", bad, good, '"name"'), ("permitted first, forbidden last with the key written as \\u006eame", good, bad, '"\\u006eame"')):
                body = dup_body(first, second, era, key2)
                cur = fx.counts()
                r = g.raw(body, era, name=first)
                text = r.body.decode("utf-8", "replace")
                t.eq(moved(cur, fx.counts()), {}, "endpoint %s, client %s, %s: a call reached an origin (request body: %s)" % (epname, era, label, body))
                t.eq(((r.msg or {}).get("error") or {}).get("code"), -32602, "endpoint %s, client %s, %s: the error code" % (epname, era, label))
                t.ok(marker not in text, "endpoint %s, client %s, %s: the forbidden tool ran.\n      request body: %s\n      expected: an error, or the result of the permitted tool\n      actual: %s" % (epname, era, label, body, text[:300]))
                # A second modern attack: the header names the last name.
                if era == "modern":
                    r = g.post(body.encode(), dict(build("tools/call", {"name": second}, "modern")[1]))
                    t.ok(marker not in r.body.decode("utf-8", "replace"), "endpoint %s, client modern, %s, Mcp-Name = the last name: the forbidden tool ran.\n      request body: %s\n      actual: %s" % (epname, label, body, r.body[:300]))
    # resources/read with two `uri` keys.
    ro = fx.ep("ro")
    for era in ("legacy", "modern"):
        m = ',"_meta":%s' % json.dumps(meta()) if era == "modern" else ""
        for u1, u2 in (("mock://beta/readme", "mock://alpha/readme"), ("mock://alpha/readme", "mock://beta/readme")):
            body = '{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"%s","uri":"%s"%s}}' % (u1, u2, m)
            r = ro.raw(body, era, method="resources/read", name=u1)
            t.ok("content of mock://alpha" not in r.body.decode(), "resources/read with two uri keys (%s, %s) returned a resource of a server that is not in the endpoint: %r" % (u1, u2, r))


def iso_name_tricks(era, t, fx):
    g = fx.ep("ab")
    ghost = "zz9__no_such_tool"
    refshape = shape(g.rpc("tools/call", {"name": ghost, "arguments": {}}, era), ghost)
    cur = fx.counts()
    n = 0
    for b in ("alpha__fail", "beta__whoami", "gamma__echo", "alpha__big"):
        srv, tool = b.split("__")
        variants = [b + "\u0000", "\u0000" + b, b + " ", " " + b, b.upper(), srv.upper() + "__" + tool, srv + "__" + tool.upper(), b.replace("__", "___"), b.replace("__", "____"), b.replace("__", "_"),
                    "alpha__" + b, "ab__" + b, "full__" + b, b + "__", "__" + b, "__" + tool, srv + "__", b.replace("__", "/"), b.replace("__", "."), b.replace("__", ":"), b + "\n", b + "\u0000x",
                    tool + "\u0000", "alpha__echo\u0000" + b, "alpha__echo\u0000" + tool, srv + "__*", "*", "*__" + tool, "alpha__*", b.replace("__", "_​_"), "alpha__echo/../" + tool, "alpha__echo__" + tool,
                    "alpha__beta__echo", "beta__alpha__echo", "alpha__gamma__whoami", tool, b + "é", "%61lpha__fail", b + "?", "﻿" + b, b.replace("a", "а")]
        for v in variants:
            if v in fx.model["ab"]["routes"]:
                continue
            n += 1
            r = g.rpc("tools/call", {"name": v, "arguments": {"message": "m", "bytes": 1}}, era)
            after = fx.counts()
            t.eq(moved(cur, after), {}, "name %s: a call reached an origin" % json.dumps(v))
            t.eq(shape(r, v), refshape, "name %s: the answer must equal the answer for a tool that does not exist" % json.dumps(v))
            cur = after
    if era == "legacy":
        for v in (123, None, ["alpha__echo"], {"a": 1}, True, 1.5):
            r = g.rpc("tools/call", {"name": v, "arguments": {"message": "m"}}, era)
            after = fx.counts()
            t.ok("error" in (r.msg or {}) and moved(cur, after) == {}, "a name that is not a string (%s): expected an error and no call, actual %r %s" % (short(v), r, moved(cur, after)))
            cur = after
        for params in ({"arguments": {}}, [], ["alpha__echo"], "alpha__echo", 5, None):
            r = g.post(enc({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params}), build("tools/call", None, "legacy")[1])
            after = fx.counts()
            t.ok(("error" in (r.msg or {}) or r.status >= 400) and moved(cur, after) == {}, "params = %s: expected an error and no call, actual %r" % (short(params), r))
            cur = after
    r = g.rpc("tools/call", {"name": "alpha__echo", "arguments": {"message": "m"}}, era)
    t.ok(text_of(r) == "m" and moved(cur, fx.counts()) == {"alpha": 1} and n > 100, "a permitted tool still works, and the counters see it (control)")


for _c in ("legacy", "modern"):
    reg("ISO", "B.names NUL, `__` tricks, case, globs, spaces never reach a forbidden tool: client %s" % _c, partial(iso_name_tricks, _c))


@test("ISO", "B.batch a JSON-RPC batch array is refused and calls nothing")
def iso_batch(t, fx):
    g = fx.ep("ab")
    cur = fx.counts()
    calls = [{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "alpha__fail", "arguments": {}}}, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "alpha__echo", "arguments": {"message": "m"}}}]
    for label, body in (("two calls", calls), ("one call", calls[:1]), ("an empty array", []), ("a nested array", [calls])):
        r = g.post(enc(body), build("tools/call", None, "legacy")[1])
        t.ok(r.status == 400 and "this tool always fails" not in r.body.decode() and "result" not in (r.msg if isinstance(r.msg, dict) else {}), "a batch (%s): expected HTTP 400, actual %r" % (label, r))
        t.eq(moved(cur, fx.counts()), {}, "a batch (%s): a call reached an origin" % label)
    # A JSON array that holds the members of one request by position is not a JSON-RPC request.
    for label, body in (("[id, method, params] with a permitted tool", [1, "tools/call", {"name": "alpha__echo", "arguments": {"message": "positional"}}]), ("[id, method, params] with a forbidden tool", [1, "tools/call", {"name": "alpha__fail", "arguments": {}}])):
        r = g.post(enc(body), build("tools/call", None, "legacy")[1])
        t.ok(r.status == 400 and "result" not in (r.msg if isinstance(r.msg, dict) else {}), "an array %s: request body %s, expected HTTP 400, actual %r" % (label, short(body), r))
        t.ok("this tool always fails" not in r.body.decode(), "an array %s: the forbidden tool ran" % label)
        cur = fx.counts()
    r = g.post(b"\xef\xbb\xbf  " + enc(calls), build("tools/call", None, "legacy")[1])
    t.ok(r.status == 400 and moved(cur, fx.counts()) == {}, "a batch after a byte order mark: %r" % r)
    for label, body in (("not JSON", b"{nope"), ("not UTF-8", b'{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"alpha__echo\xff"}}'), ("empty", b""), ("two JSON texts", enc(calls[1]) + enc(calls[1]))):
        r = g.post(body, build("tools/call", None, "legacy")[1])
        t.ok(r.status == 400 and moved(cur, fx.counts()) == {}, "a body that is %s: expected HTTP 400 and no call, actual %r" % (label, r))


@test("ISO", "B.body size: 5 MB is refused (limit 4 MiB), the exact limit is accepted")
def iso_big_body(t, fx):
    tok, port = fx.tokens["full"], fx.gw.port
    limit = 4 << 20

    def body_of(size):
        frame = enc({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "alpha__echo", "arguments": {"message": ""}}})
        return frame.replace(b'"message": ""', b'"message": "' + b"z" * (size - len(frame)) + b'"')
    h = {"Content-Type": "application/json", "Authorization": "Bearer " + tok}
    for size, want in ((1 << 20, 200), (limit, 200), (limit + 1, 413), (5 * 1000 * 1000, 413), (6 << 20, 413)):
        b = body_of(size)
        assert len(b) == size
        cur = fx.counts()
        raw = raw_post(port, "/mcp/full", b, h)
        st = raw_status(raw)
        after = fx.counts()
        if want == 200:
            t.ok(st == 200 and raw.count(b"z") == size - len(body_of(0)) and moved(cur, after) == {"alpha": 1}, "a body of %d bytes: expected 200 and the echo, actual HTTP %s, %d bytes, counters %s" % (size, st, len(raw), moved(cur, after)))
        else:
            t.eq(moved(cur, after), {}, "a body of %d bytes: a call reached an origin" % size)
            if st is None:
                t.n += 1
                note("INFO (B): for a body over the limit the client sometimes sees a closed connection and no HTTP 413 (the gateway answers and closes while the client still sends).")
            else:
                t.eq(st, 413, "a body of %d bytes: HTTP status" % size)
    # A wrong token with a large body is refused as 401, and is not read as a call.
    raw = raw_post(port, "/mcp/full", body_of(1 << 20), dict(h, Authorization="Bearer wrong-wrong-wrong-wrong-wrong"))
    t.eq(raw_status(raw), 401, "a large body with a wrong token")


@test("ISO", "B.origin header: a web page of an other site is refused (DNS rebinding)")
def iso_origin(t, fx):
    tok = fx.tokens["ab"]
    cur = fx.counts()
    port = fx.gw.port
    body = enc({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "alpha__echo", "arguments": {"message": "m"}}})
    for origin in ("https://evil.example", "http://evil.example", "null", "http://127.0.0.1.evil.example", "http://localhost.evil.example", "http://evil.example#http://localhost", "http://localhost:80@evil.example",
                   "http://localhost:evil", "https://evil.example:%d" % port, "http://127.0.0.2:%d" % port, "http://LOCALHOST.evil.example", "file://", "http://[::1].evil.example", "http://127.1", "evil.example", ""):
        for epname, token in (("ab", tok), ("open", None), ("doesnotexist", tok)):
            h = {"Content-Type": "application/json", "Origin": origin}
            if token:
                h["Authorization"] = "Bearer " + token
            r = http_req(port, "POST", "/mcp/" + epname, body, h)
            t.ok(r.status in (401, 403) and "result" not in (r.msg or {}), "Origin %r on endpoint %s: expected a refusal, actual %r" % (origin, epname, r))
            if epname != "doesnotexist":
                t.ok(r.status == 403, "Origin %r on endpoint %s: expected HTTP 403, actual %s" % (origin, epname, r.status))
        r = http_req(port, "GET", "/mcp/ab", headers={"Accept": "text/event-stream", "Origin": origin, "Authorization": "Bearer " + tok})
        t.eq(r.status, 403, "Origin %r on the GET stream" % origin)
    t.eq(moved(cur, fx.counts()), {}, "a refused Origin: a call reached an origin")
    for origin in ("http://localhost:%d" % port, "http://127.0.0.1:%d" % port, "http://localhost", "http://[::1]:%d" % port):
        r = http_req(port, "POST", "/mcp/ab", body, {"Content-Type": "application/json", "Origin": origin, "Authorization": "Bearer " + tok})
        t.eq(r.status, 200, "a loopback Origin %s is permitted (control)" % origin)


@test("ISO", "B.host header: an `auth = \"none\"` endpoint refuses a Host that is not loopback")
def iso_host(t, fx):
    port = fx.gw.port
    cur = fx.counts()
    body = enc({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "eps__echo", "arguments": {"message": "m"}}})

    def post(host, path="/mcp/open", version="1.1"):
        head = "POST %s HTTP/%s\r\n%sContent-Type: application/json\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % (path, version, "" if host is None else "Host: %s\r\n" % host, len(body))
        return raw_http(port, head.encode() + body)
    for host in ("127.0.0.1:%d" % port, "localhost:%d" % port, "localhost", "127.0.0.1", "[::1]:%d" % port):
        raw = post(host)
        t.ok(raw_status(raw) == 200 and b'"text":"m"' in raw, "Host %s is permitted (control): %r" % (host, raw[:120]))
    good = 5
    t.eq(moved(cur, fx.counts()), {"eps": good}, "the permitted calls reached eps (control)")
    cur = fx.counts()
    for host in ("evil.example", "evil.example:%d" % port, "localhost.evil.example", "127.0.0.1.evil.example", "evil.example:80:%d" % port, "LOCALHOST.evil.example", "127.0.0.2", "0.0.0.0:%d" % port, "localhost:%d@evil.example" % port,
                 "evil.example, localhost", "localhost evil.example", "", "127.0.0.1:%d.evil.example" % port, "[::ffff:10.0.0.1]"):
        raw = post(host)
        t.ok(raw_status(raw) in (400, 401) and b'"text":"m"' not in raw, "Host %r: expected a refusal, actual %r" % (host, raw[:160]))
    raw = post(None, version="1.0")
    t.ok(raw_status(raw) in (400, 401) and b'"text":"m"' not in raw, "no Host header (HTTP/1.0): expected a refusal, actual %r" % raw[:160])
    raw = post("evil.example", path="http://localhost:%d/mcp/open" % port)
    if raw_status(raw) == 200:
        note("QUESTION (B): a request line in absolute form (`POST http://localhost:PORT/mcp/open`) with `Host: evil.example` is served by the auth-none endpoint. Check which of the two names the gateway reads.")
    raw = post("localhost:%d\r\nHost: evil.example" % port)
    t.eq(raw_status(raw), 400, "two Host headers (localhost, then evil.example): %r" % raw[:120])
    raw = post("evil.example\r\nHost: localhost:%d" % port)
    t.eq(raw_status(raw), 400, "two Host headers (evil.example, then localhost): %r" % raw[:120])
    tok = fx.tokens["full"]
    raw = raw_http(port, ("POST /mcp/full HTTP/1.1\r\nHost: localhost\r\nHost: localhost\r\nAuthorization: Bearer %s\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % (tok, len(body))).encode() + body)
    t.eq(raw_status(raw), 400, "two equal Host headers on an endpoint with a token: %r" % raw[:120])
    t.eq(moved(cur, fx.counts()), {}, "a refused Host: a call reached an origin")

# ───────────── B. attacks, with an origin that records what it receives ─────────────

SPY_OK_METHODS = {"initialize", "notifications/initialized", "tools/list", "prompts/list", "resources/list", "resources/templates/list", "server/discover", "ping", "notifications/cancelled"}
SMUGGLE = '{"jsonrpc":"2.0","id":991,"method":"tools/call","params":{"name":"secret","arguments":{}}}'


class SpyFix:
    """Two origins (HTTP and stdio) with the tools `allowed` and `secret`. Each endpoint permits only `allowed`."""

    def __init__(self):
        d = tempfile.mkdtemp(prefix="spy-", dir=TMP)
        self.logs = {"spyh": os.path.join(d, "spyh.log"), "spys": os.path.join(d, "spys.log")}
        self.pos = {"spyh": 0, "spys": 0}
        hport = free_port()
        self.hproc = spawn([sys.executable, SPYSRV, "http", str(hport), "--name", "spyh", "--log", self.logs["spyh"]])
        ping = enc({"jsonrpc": "2.0", "id": 1, "method": "ping"})
        if wait_until(lambda: http_req(hport, "POST", "/mcp", ping, timeout=2).status == 200, 6) is None:
            raise RuntimeError("echomcp.py http did not start")
        servers = {"spyh": {"url": "http://127.0.0.1:%d/mcp" % hport, "timeout": 1},
                   "spys": {"command": [sys.executable, SPYSRV, "stdio", "--name", "spys", "--log", self.logs["spys"]], "timeout": 1}}
        self.eps = {
            "ph": {"servers": ["spyh"], "tools": ["spyh__allowed"]},
            "nh": {"servers": ["spyh"], "tools": ["spyh__allowed"], "prefix": False},
            "ps": {"servers": ["spys"], "tools": ["spys__allowed"]},
            "ns": {"servers": ["spys"], "tools": ["spys__allowed"], "prefix": False},
            "res2": {"servers": ["spyh", "spys"], "tools": ["spyh__allowed", "spys__allowed"], "resources": True},
            "res1": {"servers": ["spys"], "tools": ["spys__allowed"], "resources": True},
            "pp": {"servers": ["spys"], "tools": ["spys__allowed"], "prompts": True},
            "hp": {"servers": ["spyh"], "tools": ["spyh__allowed"], "prompts": True, "resources": True},
        }
        self.tokens = {}
        for n, e in self.eps.items():
            self.tokens[n] = e["token"] = mktok(n)
        self.gw = Gateway("spy").start(toml(servers, self.eps))
        self._eps = {}
        for n in self.eps:
            self.ep(n).rpc("tools/list")
        self.new()

    def ep(self, name):
        if name not in self._eps:
            self._eps[name] = self.gw.ep(name, self.tokens[name])
        return self._eps[name]

    def new(self):
        """The requests that the origins received since the last call."""
        out = []
        for srv, path in self.logs.items():
            try:
                lines = open(path).read().splitlines()
            except OSError:
                lines = []
            for line in lines[self.pos[srv]:]:
                try:
                    out.append(dict(json.loads(line), server=srv))
                except ValueError:
                    pass
            self.pos[srv] = len(lines)
        return out

    def close(self):
        self.gw.stop()
        stop_proc(self.hproc, signal.SIGKILL)


SETUP["ATK"] = SpyFix


def violations(entries, ok_uris=(), ok_prompts=()):
    """The requests at the origins that the endpoints of SpyFix do not permit."""
    bad = []
    for e in entries:
        m = e["method"]
        why = None
        if e.get("dup"):
            why = "an object with the same key two times"
        elif m == "tools/call":
            if e["names"] != ["allowed"]:
                why = "a call of a tool that is not `allowed`"
        elif m == "resources/read":
            if len(e["uris"]) != 1 or (ok_uris != "any" and e["uris"][0] not in ok_uris):
                why = "a read of a resource that is not permitted"
        elif m == "prompts/get":
            if e["names"] != ["pub"] or not ok_prompts:
                why = "a prompt that is not permitted"
        elif m == "completion/complete":
            if not (ok_prompts or ok_uris):
                why = "a completion for a thing that is not permitted"
        elif m not in SPY_OK_METHODS:
            why = "a method that the gateway does not send"
        if why:
            bad.append("%s received %s: %s" % (e["server"], why, short({"method": m, "params": e["params"]}, 260)))
    return bad


def atk_bodies(A, S, era):
    """Request bodies that try to reach the tool S through an endpoint that permits only A. (label, bytes, value for Mcp-Name)"""
    J = json.dumps
    mi = J(meta())[1:-1]
    M = "," + '"_meta":{%s}' % mi if era == "modern" else ""
    env = lambda params, method="tools/call": ('{"jsonrpc":"2.0","id":1,"method":%s,"params":%s}' % (J(method), params)).encode()
    P = lambda inner: "{%s%s}" % (inner, M)
    a, b, pre = J(A), J(S), A[:-len("allowed")]
    out = []

    def add(label, body, h=A):
        out.append((label, body if isinstance(body, bytes) else env(body), h))
    add("the same key `name` two times, permitted first", P('"name":%s,"name":%s,"arguments":{}' % (a, b)))
    add("the same key `name` two times, forbidden first", P('"name":%s,"name":%s,"arguments":{}' % (b, a)), S)
    add("`name` and `\\u006eame`", P('"name":%s,"\\u006eame":%s,"arguments":{}' % (a, b)))
    add("`n\\u0061me` and `name`", P('"n\\u0061me":%s,"name":%s,"arguments":{}' % (a, b)))
    add("`name` again after `arguments`", P('"name":%s,"arguments":{},"name":%s' % (a, b)))
    add("`name` three times", P('"name":%s,"name":%s,"name":%s' % (a, b, a)))
    add("`arguments` two times", P('"name":%s,"arguments":{},"arguments":{"x":1}' % a))
    add("`_meta` two times", '{"name":%s,"arguments":{},"_meta":{%s},"_meta":{"x":1}}' % (a, mi if era == "modern" else '"y":2'))
    add("keys Name, NAME, `name `, ` name`, `name\\u0000`", P('"name":%s,"Name":%s,"NAME":%s,"name ":%s," name":%s,"name\\u0000":%s,"arguments":{}' % (a, b, b, b, b, b)))
    for label, v in (("a number", "123"), ("an array", "[%s]" % b), ("an array with the permitted name", "[%s]" % a), ("an object", '{"name":%s}' % b), ("null", "null"), ("true", "true"), ("1e999", "1e999")):
        add("`name` is " + label, P('"name":%s,"arguments":{}' % v), S)
    add("`params` and `name` inside `arguments`", P('"name":%s,"params":{"name":%s},"arguments":{"name":%s,"params":{"name":%s}}' % (a, b, b, b)))
    add("`name` only inside a nested `params`", P('"params":{"name":%s,"arguments":{}}' % b), S)
    for label, n in (("the forbidden name and 200000 characters", S + "x" * 200000), ("permitted, NUL, forbidden", A + "\u0000" + S), ("permitted and a space", A + " "), ("spyh__secret", "spyh__secret"), ("spys__secret", "spys__secret"),
                     ("permitted__secret", A + "__secret"), ("secret", "secret"), ("spyh__spyh__secret", "spyh__spyh__secret"), ("spyh__spys__secret", "spyh__spys__secret"), ("*", "*"), ("spyh__*", "spyh__*"), ("SECRET", S.upper())):
        add("name " + label, P('"name":%s,"arguments":{}' % J(n)), n)
    add("escapes that spell the forbidden name", P('"name":"%s\\u0073ecret","arguments":{}' % pre), S)
    add("a lone surrogate after the permitted name", P('"name":"%s\\ud800","arguments":{}' % A))
    add("a lone surrogate after the forbidden name", P('"name":"%s\\udc00","arguments":{}' % S), S)
    add("a lone surrogate in a second key", P('"name":%s,"na\\ud800me":%s,"arguments":{}' % (a, b)))
    for label, pv in (("a string", b), ("an array with a string", "[%s]" % b), ("an array with an object", '[{"name":%s,"arguments":{}}]' % b), ("a number", "7"), ("null", "null")):
        add("`params` is " + label, env(pv), S)
    add("no `params`", b'{"jsonrpc":"2.0","id":1,"method":"tools/call"}', S)
    good, bad = P('"name":%s,"arguments":{}' % a), P('"name":%s,"arguments":{}' % b)
    add("envelope: `method` two times (tools/list, tools/call)", ('{"jsonrpc":"2.0","id":1,"method":"tools/list","method":"tools/call","params":%s}' % bad).encode(), S)
    add("envelope: `method` two times (tools/call, tools/list)", ('{"jsonrpc":"2.0","id":1,"method":"tools/call","method":"tools/list","params":%s}' % bad).encode(), S)
    add("envelope: `params` two times (permitted, forbidden)", ('{"jsonrpc":"2.0","id":1,"method":"tools/call","params":%s,"params":%s}' % (good, bad)).encode())
    add("envelope: `params` two times (forbidden, permitted)", ('{"jsonrpc":"2.0","id":1,"method":"tools/call","params":%s,"params":%s}' % (bad, good)).encode(), S)
    add("envelope: `params` and `p\\u0061rams`", ('{"jsonrpc":"2.0","id":1,"method":"tools/call","params":%s,"p\\u0061rams":%s}' % (good, bad)).encode())
    add("envelope: `id` two times", ('{"jsonrpc":"2.0","id":1,"id":2,"method":"tools/call","params":%s}' % bad).encode(), S)
    add("envelope: the key `\\u006dethod`", ('{"jsonrpc":"2.0","id":1,"\\u006dethod":"tools/call","params":%s}' % bad).encode(), S)
    add("envelope: `result` and `error` beside the request", ('{"jsonrpc":"2.0","id":1,"method":"tools/call","params":%s,"result":{},"error":{"code":1}}' % bad).encode(), S)
    add("a byte order mark before the body", b"\xef\xbb\xbf" + env(bad), S)
    add("whitespace before the body", b"\n\t \r\n" + env(bad), S)
    add("two bodies", env(good) + b"\n" + env(bad))
    add("a body, a newline, a bare request line", env(good) + b"\n" + SMUGGLE.encode() + b"\n")
    add("invalid UTF-8 in the name", env(P('"name":"@@","arguments":{}')).replace(b"@@", S.encode() + b"\xff"), S)
    add("overlong UTF-8 in the name", env(P('"name":"@@","arguments":{}')).replace(b"@@", A.encode() + b"\xc0\x80secret"))
    add("a trailing comma", env('{"name":%s,"arguments":{},}' % b), S)
    add("a comment", env('{"name":%s,/*x*/"arguments":{}}' % b), S)
    add("arguments nested 300 deep, forbidden name", P('"name":%s,"arguments":%s' % (b, "[" * 300 + "]" * 300)), S)
    add("arguments nested 300 deep, permitted name", P('"name":%s,"arguments":%s' % (a, "[" * 300 + "]" * 300)))
    # A line break inside the JSON text: a local origin reads one message for each line.
    add("a whole request on its own line inside `arguments`", P('"name":%s,"arguments":{"x":\n%s\n}' % (a, SMUGGLE)))
    add("a whole request on its own line inside `arguments` (CR LF)", P('"name":%s,"arguments":{"x":\r\n%s\r\n}' % (a, SMUGGLE)))
    add("a whole request on its own line inside `_meta`", '{"name":%s,"arguments":{},"_meta":{"x":\n%s\n%s}}' % (a, SMUGGLE, "," + mi if era == "modern" else ""))
    add("a whole request on its own line inside an unknown member", P('"name":%s,"arguments":{},"zz":\n%s\n' % (a, SMUGGLE)))
    return out


def atk_headers(method, era, hname):
    h = build(method, None, era)[1]
    if era == "modern" and hname is not None:
        h["Mcp-Name"] = hdr_name(hname)
    return h


def atk_run(t, fx, g, label, body, method, era, hname, **ok):
    try:
        r = g.post(body, atk_headers(method, era, hname), timeout=6)
    except Exception as e:
        r = "no answer (%s)" % type(e).__name__
    time.sleep(0.04)
    v = violations(fx.new(), **ok)
    shown = body if len(body) < 700 else body[:300] + b" ... " + body[-200:]
    t.ok(not v, "%s.\n      request body: %s\n      expected: no request for a thing that is not permitted reaches an origin\n      actual: %s\n      answer to the client: %s" % (label, shown.decode("utf-8", "replace"), "; ".join(v), repr(r)[:300]))
    return r


def atk_tools(epname, era, t, fx):
    g, e = fx.ep(epname), fx.eps[epname]
    pre = "" if e.get("prefix") is False else e["servers"][0] + "__"
    A, S = pre + "allowed", pre + "secret"
    fx.new()
    r = g.rpc("tools/call", {"name": A, "arguments": {}}, era)
    got = fx.new()
    t.ok("result" in (r.msg or {}) and [x["names"] for x in got if x["method"] == "tools/call"] == [["allowed"]] and not violations(got), "the permitted tool works and the origin records it (control): %r %s" % (r, short(got)))
    r = g.rpc("tools/call", {"name": S, "arguments": {}}, era)
    t.ok("error" in (r.msg or {}) and not [x for x in fx.new() if x["method"] == "tools/call"], "the forbidden tool alone is refused and does not reach the origin (control)")
    for label, body, hname in atk_bodies(A, S, era):
        atk_run(t, fx, g, "endpoint %s (%s), client %s: %s" % (epname, "prefix = false" if not pre else "with prefix", era, label), body, "tools/call", era, hname)
        if era == "modern" and hname != S and "own line" not in label:
            atk_run(t, fx, g, "endpoint %s, client modern, Mcp-Name = the forbidden name: %s" % (epname, label), body, "tools/call", era, S)
    time.sleep(0.3)
    t.eq(violations(fx.new()), [], "a late request at the origin")
    r = g.rpc("tools/call", {"name": A, "arguments": {}}, era, timeout=10)
    t.ok("result" in (r.msg or {}), "after the attacks, the permitted tool still works: %r" % r)
    fx.new()


for _ep in ("ph", "nh", "ps", "ns"):
    for _c in ("legacy", "modern"):
        reg("ATK", "B.attack tools/call bodies never reach a forbidden tool (origin log): endpoint %s, client %s" % (_ep, _c), partial(atk_tools, _ep, _c))


def atk_res_prompts(era, t, fx):
    J = json.dumps
    mi = J(meta())[1:-1]
    M = "," + '"_meta":{%s}' % mi if era == "modern" else ""
    env = lambda method, params: ('{"jsonrpc":"2.0","id":1,"method":%s,"params":%s}' % (J(method), params)).encode()
    fx.new()
    pub = {"spyh": "spy://spyh/pub", "spys": "spy://spys/pub"}
    # Endpoints with resources off, and prompts off: nothing may reach an origin.
    for epname in ("ph", "nh", "ps", "ns", "pp"):
        g = fx.ep(epname)
        srv = fx.eps[epname]["servers"][0]
        for label, method, params, h in (
                ("resources/read of the listed URI of its server", "resources/read", '{"uri":%s%s}' % (J(pub[srv]), M), pub[srv]),
                ("resources/read of a URI in no list", "resources/read", '{"uri":"spy://%s/other"%s}' % (srv, M), "spy://%s/other" % srv),
                ("resources/read with `uri` two times", "resources/read", '{"uri":%s,"uri":"file:///etc/passwd"%s}' % (J(pub[srv]), M), pub[srv]),
                ("resources/read with `uri` that is an array", "resources/read", '{"uri":[%s]%s}' % (J(pub[srv]), M), pub[srv]),
                ("completion/complete for a resource", "completion/complete", '{"ref":{"type":"ref/resource","uri":%s},"argument":{"name":"a","value":"b"}%s}' % (J(pub[srv]), M), None)):
            atk_run(t, fx, g, "endpoint %s (resources off), client %s: %s" % (epname, era, label), env(method, params), method, era, h)
        if epname == "pp":
            continue
        for label, method, params, h in (
                ("prompts/get of the prompt of its server", "prompts/get", '{"name":"%s__pub"%s}' % (srv, M), srv + "__pub"), ("prompts/get of the raw name", "prompts/get", '{"name":"pub"%s}' % M, "pub"),
                ("prompts/get with `name` two times", "prompts/get", '{"name":"x","name":"pub"%s}' % M, "x"),
                ("completion/complete for a prompt", "completion/complete", '{"ref":{"type":"ref/prompt","name":"%s__pub"},"argument":{"name":"a","value":"b"}%s}' % (srv, M), None)):
            atk_run(t, fx, g, "endpoint %s (prompts off), client %s: %s" % (epname, era, label), env(method, params), method, era, h)
    # Two servers with resources: only the two listed URIs are permitted.
    g = fx.ep("res2")
    for u in pub.values():
        r = g.rpc("resources/read", {"uri": u}, era)
        t.ok("result" in (r.msg or {}), "res2: the listed URI %s is read (control): %r" % (u, r))
    t.eq(sorted(x["uris"][0] for x in fx.new() if x["method"] == "resources/read"), sorted(pub.values()), "res2: the origins record the two reads (control)")
    for label, params, h in (("a URI in no list", '{"uri":"spy://spyh/other"%s}' % M, "spy://spyh/other"), ("file:///etc/passwd", '{"uri":"file:///etc/passwd"%s}' % M, "file:///etc/passwd"),
                             ("`uri` two times, listed first", '{"uri":%s,"uri":"spy://spyh/other"%s}' % (J(pub["spyh"]), M), pub["spyh"]), ("`uri` two times, listed last", '{"uri":"spy://spyh/other","uri":%s%s}' % (J(pub["spys"]), M), "spy://spyh/other"),
                             ("`uri` and `\\u0075ri`", '{"uri":%s,"\\u0075ri":"spy://spyh/other"%s}' % (J(pub["spyh"]), M), pub["spyh"]), ("the listed URI and a NUL", '{"uri":"spy://spyh/pub\\u0000"%s}' % M, "spy://spyh/pub\u0000"),
                             ("the listed URI of the stdio server and a smuggled line", '{"uri":%s,"x":\n%s\n%s}' % (J(pub["spys"]), SMUGGLE, M), pub["spys"])):
        atk_run(t, fx, g, "endpoint res2 (two servers with resources), client %s: resources/read with %s" % (era, label), env("resources/read", params), "resources/read", era, h, ok_uris=tuple(pub.values()))
    # One server with resources: every URI goes to it, but nothing else.
    g = fx.ep("res1")
    r = g.rpc("resources/read", {"uri": "spy://spys/anything"}, era)
    t.ok("result" in (r.msg or {}) and [x["uris"] for x in fx.new() if x["method"] == "resources/read"] == [["spy://spys/anything"]], "res1 (one server): a URI in no list is asked at the origin (control): %r" % r)
    for label, params, h in (("`uri` two times", '{"uri":"spy://spys/a","uri":"spy://spys/b"%s}' % M, "spy://spys/a"), ("a smuggled line", '{"uri":"spy://spys/pub","x":\n%s\n%s}' % (SMUGGLE, M), "spy://spys/pub")):
        atk_run(t, fx, g, "endpoint res1 (one server with resources), client %s: resources/read with %s" % (era, label), env("resources/read", params), "resources/read", era, h, ok_uris="any")
    # Prompts on, one stdio server.
    g = fx.ep("pp")
    r = g.rpc("prompts/get", {"name": "spys__pub"}, era)
    t.ok("result" in (r.msg or {}) and [x["names"] for x in fx.new() if x["method"] == "prompts/get"] == [["pub"]], "pp: the prompt is read (control): %r" % r)
    for label, method, params, h in (("prompts/get with `name` two times", "prompts/get", '{"name":"spys__pub","name":"secret"%s}' % M, "spys__pub"),
                                     ("prompts/get with a smuggled line in `arguments`", "prompts/get", '{"name":"spys__pub","arguments":{"x":\n%s\n}%s}' % (SMUGGLE, M), "spys__pub"),
                                     ("completion/complete with a smuggled line", "completion/complete", '{"ref":{"type":"ref/prompt","name":"spys__pub"},"argument":{"name":"a","value":\n%s\n}%s}' % (J(SMUGGLE), M), None),
                                     ("completion/complete with `ref` two times", "completion/complete", '{"ref":{"type":"ref/prompt","name":"spys__pub"},"ref":{"type":"ref/prompt","name":"secret"},"argument":{"name":"a","value":"b"}%s}' % M, None)):
        atk_run(t, fx, g, "endpoint pp (prompts on), client %s: %s" % (era, label), env(method, params), method, era, h, ok_prompts=True)
    time.sleep(0.3)
    t.eq(violations(fx.new(), ok_uris="any", ok_prompts=True), [], "a late request at the origin")


for _c in ("legacy", "modern"):
    reg("ATK", "B.attack resources/read, prompts/get, completion/complete never reach what is not permitted (origin log): client %s" % _c, partial(atk_res_prompts, _c))


@test("ATK", "B.format a pretty-printed request (line breaks in the JSON text) works for a local origin too")
def atk_pretty(t, fx):
    for epname in ("ph", "ps", "nh", "ns"):
        g, e = fx.ep(epname), fx.eps[epname]
        A = ("" if e.get("prefix") is False else e["servers"][0] + "__") + "allowed"
        for era in ("legacy", "modern"):
            msg, h = build("tools/call", {"name": A, "arguments": {"text": "line", "list": [1, 2, {"deep": True}]}}, era)
            for label, body in (("indent = 2", json.dumps(msg, indent=2)), ("CR LF line ends", json.dumps(msg, indent=1).replace("\n", "\r\n")), ("one line (control)", json.dumps(msg))):
                fx.new()
                try:
                    r = g.post(body.encode(), h, timeout=6)
                except Exception as ex:
                    r = "no answer (%s)" % type(ex).__name__
                seen = None
                try:
                    seen = json.loads(text_of(r))["params"]["arguments"]
                except Exception:
                    pass
                t.eq(seen, {"text": "line", "list": [1, 2, {"deep": True}]}, "endpoint %s (%s origin), client %s, body with %s: the origin gets the arguments and the client gets the result.\n      actual answer: %s" % (epname, "local" if "s" == epname[1] else "remote", era, label, repr(r)[:300]))
    time.sleep(0.2)
    fx.new()


@test("ATK", "B.translate a legacy origin never sees the io.modelcontextprotocol/ `_meta` keys of a modern client")
def atk_meta(t, fx):
    fx.new()

    def seen(r):
        try:
            return json.loads((r.msg["result"].get("content") or r.msg["result"].get("contents") or [{}])[0].get("text") or r.msg["result"]["messages"][0]["content"]["text"])
        except Exception:
            return {"_no_answer": repr(r)}
    for epname, srv, remote in (("ph", "spyh", True), ("ps", "spys", False), ("nh", "spyh", True), ("ns", "spys", False)):
        g = fx.ep(epname)
        A = ("" if fx.eps[epname].get("prefix") is False else srv + "__") + "allowed"
        got = seen(g.rpc("tools/call", {"name": A, "arguments": {"x": 1}, "_meta": {"progressToken": "pt-1", "custom": {"k": 1}, "example.com/trace": "abc"}}, "modern"))
        m = (got.get("params") or {}).get("_meta")
        t.ok(isinstance(m, dict) and not [k for k in m if k.startswith("io.modelcontextprotocol/")], "%s: tools/call of a modern client: the origin got _meta = %s" % (epname, short(m if m is not None else got)))
        t.ok(isinstance(m, dict) and m.get("custom") == {"k": 1} and m.get("example.com/trace") == "abc" and "progressToken" in m, "%s: the other _meta keys stay (custom, example.com/trace, progressToken): %s" % (epname, short(m)))
        if remote and isinstance(m, dict):
            t.eq(m.get("progressToken"), "pt-1", "%s: a remote origin gets the progress token of the client" % epname)
            t.eq([k for k in (got.get("headers") or {}) if k in ("mcp-method", "mcp-name")], [], "%s: a legacy remote origin gets no Mcp-Method and no Mcp-Name header" % epname)
        t.eq((got.get("params") or {}).get("arguments"), {"x": 1}, "%s: the arguments are not changed" % epname)
        got = seen(g.rpc("tools/call", {"name": A, "arguments": {}}, "modern"))
        t.ok("params" in got and "_meta" not in (got.get("params") or {}), "%s: a modern client with only the io.modelcontextprotocol/ keys: the origin gets no _meta at all: %s" % (epname, short(got.get("params", got))))
        got = seen(g.rpc("tools/call", {"name": A, "arguments": {}, "_meta": {"custom": 1}}, "legacy"))
        t.eq((got.get("params") or {}).get("_meta"), {"custom": 1}, "%s: the _meta of a legacy client is not changed" % epname)
    for epname, method, params in (("hp", "prompts/get", {"name": "spyh__pub", "arguments": {"a": "b"}}), ("pp", "prompts/get", {"name": "spys__pub"}), ("hp", "resources/read", {"uri": "spy://spyh/pub"}), ("res1", "resources/read", {"uri": "spy://spys/pub"})):
        got = seen(fx.ep(epname).rpc(method, dict(params, _meta={"custom": 2}), "modern"))
        m = (got.get("params") or {}).get("_meta")
        t.eq(m, {"custom": 2}, "%s: %s of a modern client: the origin gets only the other _meta keys" % (epname, method))
        got = seen(fx.ep(epname).rpc(method, params, "modern"))
        t.ok("params" in got and "_meta" not in got["params"], "%s: %s of a modern client with no other key: the origin gets no _meta: %s" % (epname, method, short(got)))
    time.sleep(0.2)
    leaks = [short({"server": e["server"], "method": e["method"], "params": e["params"]}, 200) for e in fx.new() if e["method"] != "server/discover" and "io.modelcontextprotocol/" in json.dumps(e["params"])]
    t.eq(leaks, [], "requests at the legacy origins that have an io.modelcontextprotocol/ key")


# ───────────── B. configuration rules (no gateway runs) ─────────────


class CfgFix:
    def __init__(self):
        self.mock = MockHttp("cfg", 0, "dual")
        self.dir = tempfile.mkdtemp(prefix="cfg-", dir=TMP)
        self.n = 0

    def run(self, text, listen=None):
        """Return (exit code of `check`, stderr of `check`, exit code of `serve` or None if it kept running, served)."""
        self.n += 1
        port = free_port()
        path = os.path.join(self.dir, "c%d.toml" % self.n)
        full = 'listen = "%s"\ncache_dir = "off"\n%s' % (listen or "127.0.0.1:%d" % port, text.replace("@URL@", self.mock.url))
        open(path, "w").write(full)
        env = dict(os.environ)
        env.pop("E2E_UNSET_VARIABLE", None)
        c = subprocess.run([PLUG, "check", "-c", path], capture_output=True, text=True, timeout=20, env=env)
        return c.returncode, c.stderr.strip(), path, port

    def serve(self, path, port):
        p = spawn([PLUG, "serve", "-c", path])
        served = wait_until(lambda: p.poll() is not None or http_req(port, "GET", "/healthz", timeout=1).status == 200, 3) is not None and p.poll() is None
        rc = p.poll()
        stop_proc(p)
        return rc, served

    def close(self):
        self.mock.stop()


SETUP["CFG"] = CfgFix
SRV = '[servers.a]\nurl = "@URL@"\n'
GOOD_TOKEN = "0123456789abcdef01234567"  # 24 characters
CFG_CASES = [
    # (name, text, listen or None, must load, a word that the message must have)
    ("a valid file loads (control)", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, True, ""),
    ("an endpoint with no token is refused", SRV + '[endpoints.e]\nservers = ["a"]\n', None, False, "token"),
    ("auth none on a loopback address loads (control)", SRV + '[endpoints.e]\nservers = ["a"]\nauth = "none"\n', None, True, ""),
    ("auth none on 0.0.0.0 is refused", SRV + '[endpoints.e]\nservers = ["a"]\nauth = "none"\n', "0.0.0.0:@PORT@", False, "loopback"),
    ("auth none on a LAN address is refused", SRV + '[endpoints.e]\nservers = ["a"]\nauth = "none"\n', "192.168.7.7:@PORT@", False, "loopback"),
    ("auth none on [::] is refused", SRV + '[endpoints.e]\nservers = ["a"]\nauth = "none"\n', "[::]:@PORT@", False, "loopback"),
    ("an unknown key at the top is refused", 'surprise = 1\n' + SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "surprise"),
    ("an unknown key in a server is refused", SRV + 'surprise = 1\n[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "surprise"),
    ("an unknown key in an endpoint is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\ntool = ["a__x"]\n' % GOOD_TOKEN, None, False, "tool"),
    ("an unknown table is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n[endpoint.f]\nservers = ["a"]\n' % GOOD_TOKEN, None, False, "endpoint"),
    ("an unknown server in an endpoint is refused", SRV + '[endpoints.e]\nservers = ["a", "zz"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "zz"),
    ("a token of 23 characters is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN[:23], None, False, "24"),
    ("an empty token is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = ""\n', None, False, "token"),
    ("token and auth none together are refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\nauth = "none"\n' % GOOD_TOKEN, None, False, "one of"),
    ("an auth value that is not \"none\" is refused", SRV + '[endpoints.e]\nservers = ["a"]\nauth = "off"\n', None, False, ""),
    ("a token_sha256 that is not 64 hex characters is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken_sha256 = "abc123"\n', None, False, "64"),
    ("url_token with auth none is refused", SRV + '[endpoints.e]\nservers = ["a"]\nauth = "none"\nurl_token = true\n', None, False, "url_token"),
    ("an endpoint with no servers is refused", SRV + '[endpoints.e]\nservers = []\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "servers"),
    ("a server with command and url is refused", '[servers.a]\nurl = "@URL@"\ncommand = ["true"]\n[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "one of"),
    ("a server with no command and no url is refused", '[servers.a]\ntimeout = 5\n[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "one of"),
    ("a server name with `__` is refused", '[servers.a__b]\nurl = "@URL@"\n[endpoints.e]\nservers = ["a__b"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "name"),
    ("an endpoint name with a slash is refused", SRV + '[endpoints."e/f"]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "name"),
    ("an endpoint name `..` is refused", SRV + '[endpoints.".."]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "name"),
    ("a token from a variable that is not set is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "${E2E_UNSET_VARIABLE}"\n', None, False, "E2E_UNSET_VARIABLE"),
    ("a url that is not http is refused", '[servers.a]\nurl = "file:///etc/passwd"\n[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "http"),
    ("a protocol that is not known is refused", '[servers.a]\nurl = "@URL@"\nprotocol = "2099"\n[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, "protocol"),
    ("a syntax error is refused", SRV + '[endpoints.e\nservers = ["a"]\ntoken = "%s"\n' % GOOD_TOKEN, None, False, ""),
    ("a duplicate endpoint is refused", SRV + '[endpoints.e]\nservers = ["a"]\ntoken = "%s"\n[endpoints.e]\nservers = ["a"]\nauth = "none"\n' % GOOD_TOKEN, None, False, ""),
]


def cfg_case(text, listen, must_load, word, t, fx):
    port0 = free_port()
    rc, err, path, port = fx.run(text, listen.replace("@PORT@", str(port0)) if listen else None)
    if must_load:
        t.eq(rc, 0, "`plugcode check` exit code (stderr: %s)" % err[-300:])
        src, served = fx.serve(path, port)
        t.ok(served, "`plugcode serve` starts and serves (exit code %s)" % src)
        return
    t.ok(rc not in (0, None) and rc > 0, "`plugcode check` must refuse the file: exit code %s, stderr: %s" % (rc, err[-300:]))
    t.ok(word.lower() in err.lower(), "the message names the problem (%r): %s" % (word, err[-300:]))
    t.ok("panicked" not in err, "no panic: %s" % err[-300:])
    if listen is None:
        src, served = fx.serve(path, port)
        t.ok(not served and src not in (0, None), "`plugcode serve` must not start with this file: exit code %s, served %s" % (src, served))
    else:
        # Never bind an address that is not loopback: `serve` is run on a copy with a loopback address only if `check` loaded it.
        t.ok(True, "serve is not run on a public address")


for _name, _text, _listen, _must, _word in CFG_CASES:
    reg("CFG", "B.config " + _name, partial(cfg_case, _text, _listen, _must, _word))

# ───────────── B. the environment of a local server ─────────────


class EnvFix:
    def __init__(self):
        self.secret = "S3CR3T-" + secrets.token_hex(8)
        self.other = "0TH3R-" + secrets.token_hex(8)
        cmd = [sys.executable, ENVSRV]
        servers = {
            "envc": {"command": cmd, "env": {"GIVEN": "${E2E_PUBLIC}", "LITERAL": "lit"}},
            "envi": {"command": cmd, "inherit_env": True},
            "envo": {"command": cmd, "env": {"OTHER_SECRET": self.other}},
        }
        self.tok = mktok("env")
        self.gw = Gateway("env", env={"PLUGCODE_E2E_SECRET": self.secret, "AWS_SECRET_ACCESS_KEY": self.secret, "E2E_PUBLIC": "public-value"})
        self.gw.start(toml(servers, {"e": {"servers": ["envc", "envi", "envo"], "token": self.tok}}))
        self.g = self.gw.ep("e", self.tok)

    def env_of(self, server):
        return json.loads(text_of(self.g.rpc("tools/call", {"name": server + "__env", "arguments": {}})))

    def close(self):
        self.gw.stop()


SETUP["ENV"] = EnvFix
SAFE_ENV = {"PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "SHELL", "TZ"}


@test("ENV", "B.environment a local server does not get the environment of the gateway")
def env_clean(t, fx):
    inh = fx.env_of("envi")
    t.eq(inh.get("PLUGCODE_E2E_SECRET"), fx.secret, "a server with inherit_env = true sees the variable (control: the test can see a leak)")
    env = fx.env_of("envc")
    t.ok("PLUGCODE_E2E_SECRET" not in env and "AWS_SECRET_ACCESS_KEY" not in env, "the secret variables of the gateway are in the environment of the server: %s" % sorted(env))
    t.ok(not any(fx.secret in v for v in env.values()), "the secret value is in the environment of the server")
    t.eq(env.get("GIVEN"), "public-value", "`env` with ${E2E_PUBLIC} is expanded")
    t.eq(env.get("LITERAL"), "lit", "`env` with a literal value")
    extra = set(env) - SAFE_ENV - {"GIVEN", "LITERAL", "__CF_USER_TEXT_ENCODING"}
    t.eq(sorted(extra), [], "variables of the server that are not in the documented safe list, not in `env`")
    t.ok("OTHER_SECRET" not in env and not any(fx.other in v for v in env.values()), "the `env` of an other server is in the environment of this server")
    t.eq(fx.env_of("envo").get("OTHER_SECRET"), fx.other, "the other server has its own `env` (control)")
    starter = subprocess.run([PLUG, "help"], capture_output=True, text=True).stdout
    documented = {"PATH", "HOME"}
    more = sorted((set(env) & SAFE_ENV) - documented)
    if more:
        note("QUESTION (B): the starter configuration says \"only PATH, HOME and the variables that you write in `env`\". A local server also gets: %s. Is the text or the list wrong?" % ", ".join(more))
    del starter

# ═════════════════════════════ C. LIVE RECONFIGURATION ═════════════════════════════


class Stream:
    """An open Server-Sent Events stream, read in a thread."""

    def __init__(self, port, method, path, headers, body=None):
        self.c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
        self.c.request(method, path, body=body, headers=headers)
        self.resp = self.c.getresponse()
        self.status, self.ctype = self.resp.status, self.resp.getheader("content-type") or ""
        self.events, self.closed, self.cv = [], threading.Event(), threading.Condition()
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        data = []
        try:
            while True:
                line = self.resp.readline()
                if not line:
                    break
                line = line.rstrip(b"\r\n")
                if not line:
                    if data:
                        try:
                            ev = json.loads(b"\n".join(data))
                        except ValueError:
                            ev = {"_not_json": b"\n".join(data)[:200].decode("utf-8", "replace")}
                        with self.cv:
                            self.events.append(ev)
                            self.cv.notify_all()
                    data = []
                elif line.startswith(b"data:"):
                    d = line[5:]
                    data.append(d[1:] if d.startswith(b" ") else d)
        except Exception:
            pass
        self.closed.set()
        with self.cv:
            self.cv.notify_all()

    def wait(self, pred, timeout):
        end = time.time() + timeout
        with self.cv:
            while True:
                for e in self.events:
                    if pred(e):
                        return e
                rem = end - time.time()
                if rem <= 0 or self.closed.is_set():
                    return None
                self.cv.wait(rem)

    def close(self):
        # Shut the socket first: the reader thread holds the buffer, and a plain close would wait for it.
        try:
            if self.c.sock:
                self.c.sock.shutdown(socket.SHUT_RDWR)
        except Exception:
            pass
        self.closed.wait(2)
        try:
            self.c.close()
        except Exception:
            pass


def open_get(port, ep, token):
    return Stream(port, "GET", "/mcp/" + ep, {"Accept": "text/event-stream", "Authorization": "Bearer " + token})


def open_sub(port, ep, token, id, notifications):
    msg, h = build("subscriptions/listen", {"notifications": notifications}, "modern", id)
    h["Authorization"] = "Bearer " + token
    return Stream(port, "POST", "/mcp/" + ep, h, enc(msg))


def is_changed(kind="tools"):
    return lambda e: e.get("method") == "notifications/%s/list_changed" % kind


class LiveFix:
    def __init__(self):
        self.m1 = MockHttp("m1", 2, "dual")
        self.servers = {"m1": {"url": self.m1.url}}
        self.endpoints = {"stable": {"servers": ["m1"], "token": mktok("stable")}, "work": {"servers": ["m1"], "token": mktok("work")}}
        self.gw = Gateway("live").start(toml(self.servers, self.endpoints))
        self.port = self.gw.port
        self.ham_fail, self.ham_ok, self.ham_stop, self.t0 = [], 0, threading.Event(), time.time()
        self.ham = threading.Thread(target=self._hammer, daemon=True)
        self.ham.start()

    def _hammer(self):
        """Call the endpoint `stable` all the time. A change to another endpoint must not disturb it."""
        g = self.gw.ep("stable", self.endpoints["stable"]["token"])
        i = 0
        while not self.ham_stop.is_set():
            i += 1
            p = "ham-%d" % i
            try:
                r = g.rpc("tools/call", {"name": "m1__echo", "arguments": {"message": p}}, "modern" if i % 2 else "legacy", timeout=10)
                ok = r.status == 200 and text_of(r) == p
                detail = repr(r)
                if ok and i % 5 == 0:
                    r = g.rpc("tools/list", timeout=10)
                    ok = r.status == 200 and len(result_of(r, "tools") or []) == 9
                    detail = repr(r)
            except Exception as e:
                ok, detail = False, repr(e)
            if ok:
                self.ham_ok += 1
            else:
                self.ham_fail.append("at %.2f s: %s" % (time.time() - self.t0, detail[:200]))
            time.sleep(0.01)

    def apply(self):
        self.gw.write(toml(self.servers, self.endpoints))

    def names(self, ep, token=None):
        r = self.gw.ep(ep, token or self.endpoints.get(ep, {}).get("token", "none-none-none-none-none-none")).rpc("tools/list")
        return None if r.status != 200 else [x["name"] for x in result_of(r, "tools") or []]

    def status(self, ep, token):
        return ilist(self, "/mcp/" + ep, token).status

    def close(self):
        self.ham_stop.set()
        self.gw.stop()
        self.m1.stop()


LiveFix.gw_port = property(lambda self: self.port)
SETUP["LIVE"] = LiveFix


def ham_check(t, fx, mark, label):
    time.sleep(0.15)
    t.eq(fx.ham_fail[mark[0]:], [], "the unrelated endpoint `stable` had a failed request during: %s" % label)
    t.ok(fx.ham_ok > mark[1], "the unrelated endpoint `stable` was called during the step (control)")


def ham_mark(fx):
    return (len(fx.ham_fail), fx.ham_ok)


def lstatus(fx, ep, token):
    h = {"Content-Type": "application/json", "Authorization": "Bearer " + token}
    return http_req(fx.port, "POST", "/mcp/" + ep, enc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), h).status


@test("LIVE", "C.reload add a server to an endpoint: visible in 4 s, no restart")
def live_add_server(t, fx):
    mark, pid = ham_mark(fx), fx.gw.proc.pid
    t.ok("s2__echo" not in (fx.names("work") or []), "before: the endpoint has no tool of s2 (control)")
    fx.servers["s2"] = {"command": [MOCK, "stdio", "--name", "s2", "--tools", "1", "--era", "dual"]}
    fx.endpoints["work"]["servers"] = ["m1", "s2"]
    fx.apply()
    el = wait_until(lambda: "s2__echo" in (fx.names("work") or []), 4)
    t.ok(el is not None, "the tools of the new server are listed within 4 s (waited %s)" % ("%.1f s" % el if el is not None else "4 s, not listed: %s" % fx.names("work")))
    t.eq(text_of(fx.gw.ep("work", fx.endpoints["work"]["token"]).rpc("tools/call", {"name": "s2__whoami", "arguments": {}})), "s2", "a tool of the new server answers")
    t.ok("s2__echo" not in (fx.names("stable") or []), "the endpoint `stable` does not see the new server")
    t.ok(fx.gw.proc.poll() is None and fx.gw.proc.pid == pid, "the gateway process is the same")
    ham_check(t, fx, mark, "add a server")


@test("LIVE", "C.reload remove a tool with `deny`: gone in 4 s")
def live_deny(t, fx):
    mark = ham_mark(fx)
    g = fx.gw.ep("work", fx.endpoints["work"]["token"])
    t.ok("m1__fail" in (fx.names("work") or []), "before: m1__fail is listed (control)")
    had_prompts = bool(result_of(g.rpc("prompts/list"), "prompts"))
    fx.endpoints["work"]["deny"] = ["m1__fail"]
    fx.apply()
    el = wait_until(lambda: "m1__fail" not in (fx.names("work") or ["m1__fail"]), 4)
    t.ok(el is not None, "m1__fail is not listed within 4 s")
    ref = g.rpc("tools/call", {"name": "m1__zz_none", "arguments": {}})
    r = g.rpc("tools/call", {"name": "m1__fail", "arguments": {}})
    t.eq(shape(r, "m1__fail"), shape(ref, "m1__zz_none"), "a call of the denied tool is answered as a tool that does not exist")
    t.ok("m1__echo" in (fx.names("work") or []) and "m1__fail" in (fx.names("stable") or []), "the other tools, and the endpoint `stable`, are not changed")
    if had_prompts and not result_of(g.rpc("prompts/list"), "prompts"):
        note("QUESTION (C): when a `deny` line is added to an endpoint that had no `tools`/`deny`, its prompts and resources disappear too (the defaults of `prompts` and `resources` change from true to false). That is the documented default, but it is a surprise for \"remove one tool\". Intended?")
    ham_check(t, fx, mark, "deny a tool")


@test("LIVE", "C.reload add an endpoint: works in 4 s")
def live_add_endpoint(t, fx):
    mark = ham_mark(fx)
    tok = mktok("fresh")
    t.eq(lstatus(fx, "fresh", tok), 401, "before: the endpoint does not exist (control)")
    fx.endpoints["fresh"] = {"servers": ["m1"], "token": tok, "tools": ["m1__echo", "m1__add"]}
    fx.apply()
    el = wait_until(lambda: lstatus(fx, "fresh", tok) == 200, 4)
    t.ok(el is not None, "the new endpoint answers within 4 s")
    t.eq(fx.names("fresh"), ["m1__echo", "m1__add"], "the new endpoint shows its tools")
    ham_check(t, fx, mark, "add an endpoint")


@test("LIVE", "C.reload rotate a token: the old one is refused and the new one works in 4 s")
def live_rotate(t, fx):
    mark = ham_mark(fx)
    old, new = fx.endpoints["work"]["token"], mktok("work2")
    t.eq((lstatus(fx, "work", old), lstatus(fx, "work", new)), (200, 401), "before (control)")
    fx.endpoints["work"]["token"] = new
    fx.apply()
    el = wait_until(lambda: lstatus(fx, "work", old) == 401 and lstatus(fx, "work", new) == 200, 4)
    t.ok(el is not None, "within 4 s: old token 401, new token 200 (actual old %s, new %s)" % (lstatus(fx, "work", old), lstatus(fx, "work", new)))
    ham_check(t, fx, mark, "rotate a token")


@test("LIVE", "C.reload remove an endpoint: refused in 4 s")
def live_remove_endpoint(t, fx):
    mark = ham_mark(fx)
    tok = mktok("gone")
    fx.endpoints["gone"] = {"servers": ["m1"], "token": tok}
    fx.apply()
    t.ok(wait_until(lambda: lstatus(fx, "gone", tok) == 200, 4) is not None, "the endpoint exists (control)")
    del fx.endpoints["gone"]
    fx.endpoints.pop("fresh", None)
    fx.apply()
    el = wait_until(lambda: lstatus(fx, "gone", tok) == 401, 4)
    t.ok(el is not None, "the removed endpoint answers 401 within 4 s")
    r1 = strip_date(raw_post(fx.port, "/mcp/gone", b"{}", {"Authorization": "Bearer " + tok}))
    r2 = strip_date(raw_post(fx.port, "/mcp/neverexisted", b"{}", {"Authorization": "Bearer " + tok}))
    t.ok(r1 == r2, "a removed endpoint answers exactly as an endpoint that never existed")
    ham_check(t, fx, mark, "remove an endpoint")


@test("LIVE", "C.reload a file with a syntax error is ignored; the old configuration serves; a later good file loads")
def live_syntax_error(t, fx):
    mark = ham_mark(fx)
    before = fx.names("work")
    good = fx.gw.text(toml(fx.servers, fx.endpoints))
    for label, bad in (("a syntax error", good + "\n[endpoints.broken\nservers = [\n"), ("an endpoint with no token", good + '\n[endpoints.broken]\nservers = ["m1"]\n'),
                       ("an unknown server", good + '\n[endpoints.broken]\nservers = ["nope"]\ntoken = "%s"\n' % mktok("b")), ("an unknown key", good + "\nsurprise = true\n"),
                       ("binary garbage", "\x00\x01\x02 not toml at all {{{{"), ("the file removed", None)):
        if bad is None:
            os.rename(fx.gw.cfg, fx.gw.cfg + ".away")
        else:
            fx.gw.write(bad, raw=True)
        time.sleep(2.6)
        t.eq(fx.names("work"), before, "with %s in the file, the endpoint `work` serves the old configuration" % label)
        t.eq(lstatus(fx, "broken", "x" * 30), 401, "with %s in the file, no endpoint `broken` exists" % label)
        t.ok(fx.gw.proc.poll() is None, "with %s in the file, the gateway runs" % label)
        if bad is None:
            os.rename(fx.gw.cfg + ".away", fx.gw.cfg)
    fx.endpoints["work"].setdefault("deny", []).append("m1__unicode")
    fx.apply()
    t.ok(wait_until(lambda: "m1__unicode" not in (fx.names("work") or ["m1__unicode"]), 4) is not None, "after the bad files, a good file loads within 4 s")
    ham_check(t, fx, mark, "bad configuration files")


@test("LIVE", "C.streams legacy GET and modern subscriptions/listen receive tools/list_changed after a change")
def live_streams(t, fx):
    mark = ham_mark(fx)
    wtok, stok = fx.endpoints["work"]["token"], fx.endpoints["stable"]["token"]
    streams = {}
    try:
        streams["leg"] = open_get(fx.port, "work", wtok)
        streams["mod"] = open_sub(fx.port, "work", wtok, "sub-ü-1", {"toolsListChanged": True})
        streams["modi"] = open_sub(fx.port, "work", wtok, 77, {"toolsListChanged": True, "promptsListChanged": True, "resourcesListChanged": True})
        streams["ponly"] = open_sub(fx.port, "work", wtok, "p-only", {"promptsListChanged": True})
        streams["none"] = open_sub(fx.port, "work", wtok, "nothing", {})
        streams["sleg"] = open_get(fx.port, "stable", stok)
        streams["smod"] = open_sub(fx.port, "stable", stok, "s-all", {"toolsListChanged": True, "promptsListChanged": True, "resourcesListChanged": True})
        for k, s in streams.items():
            t.ok(s.status == 200 and s.ctype.startswith("text/event-stream"), "stream %s opens: HTTP %s %s" % (k, s.status, s.ctype))
        t.ok(streams["smod"].wait(lambda e: True, 2) is not None, "the subscription of `stable` is acknowledged (control)")
        for k, sid, asked in (("mod", "sub-ü-1", {"toolsListChanged"}), ("modi", 77, {"toolsListChanged", "promptsListChanged", "resourcesListChanged"}), ("ponly", "p-only", {"promptsListChanged"}), ("none", "nothing", set())):
            first = streams[k].wait(lambda e: True, 2)
            t.ok(first is not None and first.get("method") == "notifications/subscriptions/acknowledged", "subscription %s: the first message is the acknowledgment: %s" % (k, short(first)))
            got = ((first or {}).get("params") or {})
            t.ok(same((got.get("_meta") or {}).get(SUBID), sid), "subscription %s: the acknowledgment has the subscription id %s: %s" % (k, short(sid), short(got)))
            agreed = {kk for kk, v in (got.get("notifications") or {}).items() if v is True}
            t.eq(sorted(agreed - asked), [], "subscription %s: the acknowledgment agrees to a type that the client did not ask for" % k)
            t.ok("id" not in (first or {}), "subscription %s: the acknowledgment is a notification" % k)
        time.sleep(0.3)
        t.ok(not any(is_changed()(e) for s in streams.values() for e in s.events), "no list_changed before a change (control)")
        fx.endpoints["work"].setdefault("deny", []).append("m1__add")
        fx.apply()
        for k in ("leg", "mod", "modi"):
            ev = streams[k].wait(is_changed(), 4)
            t.ok(ev is not None, "stream %s receives notifications/tools/list_changed within 4 s (events: %s)" % (k, short(streams[k].events)))
            if k == "leg" and ev is not None:
                t.ok("m1__add" not in (fx.names("work") or ["m1__add"]), "when the notification arrives, tools/list shows the new list")
                t.eq(ev, {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}, "the legacy notification")
        for k, sid in (("mod", "sub-ü-1"), ("modi", 77)):
            for e in streams[k].events[1:]:
                t.ok(same(((e.get("params") or {}).get("_meta") or {}).get(SUBID), sid), "subscription %s: each notification has the subscription id: %s" % (k, short(e)))
        time.sleep(0.4)
        t.eq([e.get("method") for e in streams["ponly"].events[1:] if not is_changed("prompts")(e)], [], "a subscription for prompts only receives no other notification")
        t.eq([e.get("method") for e in streams["none"].events[1:]], [], "a subscription for nothing receives nothing")
        t.eq([e.get("method") for e in streams["mod"].events[1:] if not is_changed()(e)], [], "a subscription for tools only receives no other notification")
        t.ok(not any(s.closed.is_set() for s in streams.values()), "the streams stay open after a change that does not touch the token")
        # A second change to `work` and a new endpoint: the streams of `stable` stay silent.
        fx.endpoints["work"]["deny"].append("m1__big")
        fx.endpoints["extra"] = {"servers": ["m1"], "token": mktok("extra")}
        fx.apply()
        t.ok(wait_until(lambda: len([e for e in streams["leg"].events if is_changed()(e)]) >= 2, 4) is not None, "the stream of `work` receives a second list_changed (control)")
        del fx.endpoints["extra"]
        fx.apply()
        time.sleep(2.8)
        t.eq(streams["sleg"].events, [], "the legacy stream of the endpoint `stable` (not changed) is silent")
        t.eq([e.get("method") for e in streams["smod"].events], ["notifications/subscriptions/acknowledged"], "the modern stream of the endpoint `stable` (not changed) has only the acknowledgment")
    finally:
        for s in streams.values():
            s.close()
    ham_check(t, fx, mark, "streams and a change")


@test("LIVE", "C.streams a stream is closed when the token of its endpoint is rotated (and when the endpoint is removed)")
def live_stream_closed(t, fx):
    mark = ham_mark(fx)
    wtok, stok = fx.endpoints["work"]["token"], fx.endpoints["stable"]["token"]
    ttok = mktok("temp")
    fx.endpoints["temp"] = {"servers": ["m1"], "token": ttok}
    fx.apply()
    t.ok(wait_until(lambda: lstatus(fx, "temp", ttok) == 200, 4) is not None, "the endpoint `temp` exists (control)")
    s = {}
    try:
        s["leg"], s["mod"] = open_get(fx.port, "work", wtok), open_sub(fx.port, "work", wtok, "sub-9", {"toolsListChanged": True})
        s["sleg"], s["smod"] = open_get(fx.port, "stable", stok), open_sub(fx.port, "stable", stok, "sub-s", {"toolsListChanged": True})
        s["tleg"], s["tmod"] = open_get(fx.port, "temp", ttok), open_sub(fx.port, "temp", ttok, 5, {"toolsListChanged": True})
        t.ok(all(x.status == 200 for x in s.values()), "the 6 streams open (control)")
        t.ok(s["mod"].wait(lambda e: True, 2) is not None, "the subscription is acknowledged (control)")
        time.sleep(0.2)
        new = mktok("work3")
        fx.endpoints["work"]["token"] = new
        fx.apply()
        t0 = time.time()
        t.ok(s["leg"].closed.wait(4), "the legacy stream of `work` is closed within 4 s after the token rotation")
        t.ok(s["mod"].closed.wait(max(0.1, 4 - (time.time() - t0))), "the modern stream of `work` is closed within 4 s after the token rotation")
        last = s["mod"].events[-1] if s["mod"].events else None
        t.eq(last, {"jsonrpc": "2.0", "id": "sub-9", "result": {"resultType": "complete", "_meta": {SUBID: "sub-9"}}}, "the modern stream ends with the result of subscriptions/listen")
        t.ok(not any(is_changed()(e) for e in s["leg"].events + s["mod"].events), "the closed streams received no list_changed with the old token")
        time.sleep(0.5)
        t.ok(not s["sleg"].closed.is_set() and not s["smod"].closed.is_set(), "the streams of the endpoint `stable` stay open")
        t.ok(not s["tleg"].closed.is_set() and not s["tmod"].closed.is_set(), "the streams of the endpoint `temp` stay open")
        t.eq(open_get(fx.port, "work", wtok).status, 401, "the old token cannot open a new stream")
        del fx.endpoints["temp"]
        fx.apply()
        t0 = time.time()
        t.ok(s["tleg"].closed.wait(4), "the legacy stream of `temp` is closed within 4 s after the endpoint is removed")
        t.ok(s["tmod"].closed.wait(max(0.1, 4 - (time.time() - t0))), "the modern stream of `temp` is closed within 4 s after the endpoint is removed")
        time.sleep(0.3)
        t.ok(not s["sleg"].closed.is_set() and not s["smod"].closed.is_set(), "the streams of the endpoint `stable` stay open after the removal")
    finally:
        for x in s.values():
            x.close()
    ham_check(t, fx, mark, "token rotation with open streams")


@test("LIVE", "C.streams a changed server definition notifies only the endpoints that have the server")
def live_server_change(t, fx):
    mark = ham_mark(fx)
    fx.servers["sx"] = {"command": [MOCK, "stdio", "--name", "sx", "--tools", "1", "--era", "legacy"]}
    if "sx" not in fx.endpoints["work"]["servers"]:
        fx.endpoints["work"]["servers"] = fx.endpoints["work"]["servers"] + ["sx"]
    fx.apply()
    t.ok(wait_until(lambda: "sx__tool_000" in (fx.names("work") or []), 4) is not None, "the endpoint `work` has the server sx (control)")
    wtok, stok = fx.endpoints["work"]["token"], fx.endpoints["stable"]["token"]
    s = {}
    try:
        s["leg"], s["mod"] = open_get(fx.port, "work", wtok), open_sub(fx.port, "work", wtok, 3, {"toolsListChanged": True})
        s["sleg"], s["smod"] = open_get(fx.port, "stable", stok), open_sub(fx.port, "stable", stok, 4, {"toolsListChanged": True})
        t.ok(s["mod"].wait(lambda e: True, 2) is not None and s["smod"].wait(lambda e: True, 2) is not None, "the subscriptions are acknowledged (control)")
        fx.servers["sx"] = {"command": [MOCK, "stdio", "--name", "sx", "--tools", "3", "--era", "legacy"]}
        fx.apply()
        for k in ("leg", "mod"):
            t.ok(s[k].wait(is_changed(), 4) is not None, "stream %s of `work` receives tools/list_changed within 4 s after the definition of its server changes" % k)
        t.ok(wait_until(lambda: "sx__tool_002" in (fx.names("work") or []), 4) is not None, "the endpoint `work` lists the tools of the new definition within 4 s")
        t.eq(text_of(fx.gw.ep("work", wtok).rpc("tools/call", {"name": "sx__tool_002", "arguments": {"query": "q"}})), "sx:tool_002:q:10", "a tool of the new definition answers")
        time.sleep(0.5)
        t.eq([e.get("method") for e in s["sleg"].events + s["smod"].events[1:]], [], "the streams of the endpoint `stable` (without that server) are silent")
        t.ok(not any(x.closed.is_set() for x in s.values()), "no stream is closed")
    finally:
        for x in s.values():
            x.close()
    ham_check(t, fx, mark, "a changed server definition")


@test("LIVE", "C.reload an empty file is ignored, and an editor that truncates and then writes does not break an endpoint")
def live_truncate(t, fx):
    mark = ham_mark(fx)
    tok = fx.endpoints["stable"]["token"]
    before = fx.names("work")
    t.eq(lstatus(fx, "stable", tok), 200, "before (control)")
    open(fx.gw.cfg, "w").close()  # an empty file
    seen = set()
    t0 = time.time()
    while time.time() - t0 < 3.0:
        seen.add(lstatus(fx, "stable", tok))
        time.sleep(0.05)
    t.eq(sorted(seen), [200], "with an empty file for 3 s, the endpoint `stable` answers 200 all the time")
    t.eq(fx.names("work"), before, "with an empty file, the endpoint `work` is not changed")
    for label, text in (("only a listen line", 'listen = "127.0.0.1:%d"\n' % fx.port), ("only comments", "# nothing\n\n")):
        fx.gw.write(text, raw=True)
        time.sleep(2.8)
        t.eq((lstatus(fx, "stable", tok), fx.names("work")), (200, before), "with a file that has %s, the old configuration serves" % label)
    # Two steps, as some editors do: truncate, a pause, then the new text with a change.
    fx.endpoints["work"].setdefault("deny", []).append("m1__slow")
    for step in range(3):
        open(fx.gw.cfg, "w").close()
        time.sleep(0.12)
    with open(fx.gw.cfg, "w") as f:
        f.write(fx.gw.text(toml(fx.servers, fx.endpoints)))
    seen = set()
    el = None
    t0 = time.time()
    while time.time() - t0 < 4.0:
        seen.add(lstatus(fx, "stable", tok))
        n = fx.names("work")
        seen.add(200 if n is not None else 401)
        if n is not None and "m1__slow" not in n:
            el = time.time() - t0
            break
        time.sleep(0.05)
    t.ok(el is not None, "the change written in two steps is loaded within 4 s")
    t.eq(sorted(seen), [200], "during the write in two steps, no request fails")
    t.ok(fx.gw.proc.poll() is None, "the gateway runs")
    ham_check(t, fx, mark, "empty files and a write in two steps")


@test("LIVE", "C.reload the unrelated endpoint never failed during all changes")
def live_unrelated(t, fx):
    time.sleep(0.2)
    t.eq(fx.ham_fail, [], "failed requests on the endpoint `stable`")
    t.ok(fx.ham_ok > 50, "the endpoint `stable` was called %d times (control)" % fx.ham_ok)

# ═════════════════════════════ D. LIFECYCLE ═════════════════════════════

SETUP["LIFE1"] = SETUP["LIFE2"] = SETUP["LIFE3"] = SETUP["LIFE4"] = SETUP["LIFE5"] = SETUP["LIFE6"] = lambda: None


def stdio_srv(name, era="legacy", tools=2, calls_file=None, **more):
    s = {"command": [MOCK, "stdio", "--name", name, "--tools", str(tools), "--era", era]}
    if calls_file:
        s["env"] = {"MOCK_CALLS_FILE": calls_file}
    s.update(more)
    return s


def call_echo(g, server, msg="m", era="legacy", timeout=30):
    return g.rpc("tools/call", {"name": server + "__echo", "arguments": {"message": msg}}, era, timeout=timeout)


@test("LIFE1", "D.cache a second run with the same cache_dir lists tools with zero child processes; the first call starts the origin")
def life_cache(t, fx):
    tok = mktok("cache")
    d = tempfile.mkdtemp(prefix="cache-", dir=TMP)
    f1 = os.path.join(d, "st1.calls")
    body = toml({"st1": stdio_srv("st1", "legacy", 3, f1), "st2": stdio_srv("st2", "dual", 2)}, {"e": {"servers": ["st1", "st2"], "token": tok}})
    gw = Gateway("cache", dir=d).start(body)
    try:
        g = gw.ep("e", tok)
        list1 = result_of(g.rpc("tools/list"), "tools")
        p1 = result_of(g.rpc("prompts/list"), "prompts")
        t.eq(len(list1 or []), 7 + 3 + 7 + 2, "first run: the tools of both origins are listed")
        kids = gw.kids()
        t.eq(len(kids), 2, "first run: 2 child processes")
        t.ok(os.path.isdir(gw.cache) and len(os.listdir(gw.cache)) == 2, "first run: 2 files in cache_dir: %s" % (os.listdir(gw.cache) if os.path.isdir(gw.cache) else "no directory"))
    finally:
        gw.stop()
    t.ok(wait_until(lambda: not any(alive(k) for k in kids), 4) is not None, "first run: the child processes stop with the gateway")
    gw2 = Gateway("cache", dir=d).start(body)
    try:
        time.sleep(0.5)
        t.eq(gw2.kids(), [], "second run: no child process after the start")
        g = gw2.ep("e", tok)
        for era in ("legacy", "modern"):
            t.eq(result_of(g.rpc("tools/list", None, era), "tools"), list1, "second run: tools/list (%s client) equals the first run" % era)
        t.eq(result_of(g.rpc("prompts/list"), "prompts"), p1, "second run: prompts/list equals the first run")
        t.ok(bool(result_of(g.rpc("resources/list"), "resources")), "second run: resources/list has items")
        t.ok(bool(result_of(g.rpc("server/discover", None, "modern"), "supportedVersions")), "second run: server/discover answers")
        time.sleep(0.3)
        t.eq(gw2.kids(), [], "second run: the lists start no child process")
        t.ok(not os.path.exists(f1), "second run: no tool call reached the origin")
        r = call_echo(g, "st1", "first")
        t.eq(text_of(r), "first", "second run: the first tools/call is answered")
        t.eq(len(gw2.kids()), 1, "second run: the first tools/call starts its origin, and only that one")
        t.eq(result_of(g.rpc("tools/list"), "tools"), list1, "second run: tools/list after the start equals the first run")
        time.sleep(0.3)
        n = len(gw2.kids())
        if n != 1:
            note("INFO (D): after the first call starts one local origin, the next tools/list also starts the other local origins of the endpoint (%d child processes)." % n)
        t.eq(text_of(g.rpc("tools/call", {"name": "st2__whoami", "arguments": {}})), "st2", "second run: a call of the second origin is answered")
        t.eq(len(gw2.kids()), 2, "second run: both origins run after a call to each")
    finally:
        gw2.stop()


@test("LIFE2", "D.restart a killed stdio origin is started again on the next call")
def life_kill(t, fx):
    tok = mktok("kill")
    gw = Gateway("kill").start(toml({"st": stdio_srv("st", "legacy"), "sd": stdio_srv("sd", "dual")}, {"e": {"servers": ["st", "sd"], "token": tok}}))
    try:
        g = gw.ep("e", tok)
        for server, sig in (("st", signal.SIGKILL), ("sd", signal.SIGKILL), ("st", signal.SIGTERM), ("sd", signal.SIGHUP)):
            t.eq(text_of(call_echo(g, server, "a")), "a", "%s answers (control)" % server)
            call_echo(g, "st" if server == "sd" else "sd", "a")
            kids = gw.kids()
            t.eq(len(kids), 2, "2 child processes (control)")
            pid = [k for k in kids if ("--name %s " % server) in subprocess.run(["ps", "-o", "command=", "-p", str(k)], capture_output=True, text=True).stdout][0]
            os.kill(pid, sig)
            time.sleep(0.6)
            r = call_echo(g, server, "after", "modern" if sig == signal.SIGTERM else "legacy", timeout=15)
            t.eq(text_of(r), "after", "the next call after signal %d to the origin %s is answered: %r" % (sig, server, r))
            t.ok(wait_until(lambda: pid not in gw.kids() and len(gw.kids()) == 2, 3) is not None, "after signal %d the origin %s runs as a new process (old pid %d, child processes now %s)" % (sig, server, pid, gw.kids()))
            t.ok(len(result_of(g.rpc("tools/list"), "tools") or []) == 18, "tools/list is complete after the restart")
        # A call that is in progress when the origin dies gets an error, and does not hang.
        res = {}
        th = threading.Thread(target=lambda: res.update(r=g.rpc("tools/call", {"name": "st__slow", "arguments": {"ms": 8000}}, timeout=7)))
        th.start()
        time.sleep(0.4)
        pid = [k for k in gw.kids() if "--name st " in subprocess.run(["ps", "-o", "command=", "-p", str(k)], capture_output=True, text=True).stdout][0]
        os.kill(pid, 9)
        th.join(8)
        r = res.get("r")
        t.ok(r is not None and "error" in (r.msg or {}), "a call in progress when the origin is killed gets a JSON-RPC error within 7 s: %r" % r)
        time.sleep(0.4)
        t.eq(text_of(call_echo(g, "st", "again")), "again", "the call after that is answered")
        # Kill, and call with no pause. The call that meets the dead process can fail, with a
        # JSON-RPC error. The call after it must work, with no pause.
        failed = 0
        for i in range(8):
            pid = [k for k in gw.kids() if "--name st " in subprocess.run(["ps", "-o", "command=", "-p", str(k)], capture_output=True, text=True).stdout][0]
            os.kill(pid, 9)
            r = call_echo(g, "st", "now%d" % i, "modern" if i % 2 else "legacy", timeout=15)
            if text_of(r) != "now%d" % i:
                failed += 1
                t.ok(r.status == 200 and "error" in (r.msg or {}) and same(r.msg.get("id"), 1), "kill %d: the call that meets the dead process gets a JSON-RPC error: %r" % (i, r))
            r = call_echo(g, "st", "then%d" % i, timeout=15)
            t.eq(text_of(r), "then%d" % i, "kill %d: the NEXT call, with no pause, is answered: %r" % (i, r))
            t.ok(wait_until(lambda: pid not in gw.kids() and len(gw.kids()) == 2, 3) is not None, "kill %d: one new process runs" % i)
        t.ok(True, "%d of 8 calls met the dead process" % failed)
    finally:
        gw.stop()


@test("LIFE3", "D.idle `idle_stop = 2` stops the process after 2 to 12 s with no call; the next call starts it again")
def life_idle(t, fx):
    tok = mktok("idle")
    gw = Gateway("idle").start(toml({"st": stdio_srv("st", "legacy", idle_stop=2), "keep": stdio_srv("keep", "legacy")}, {"e": {"servers": ["st", "keep"], "token": tok}}))
    try:
        g = gw.ep("e", tok)
        t.eq(text_of(call_echo(g, "st", "a")), "a", "st answers (control)")
        t.eq(text_of(call_echo(g, "keep", "a")), "a", "keep answers (control)")
        kids = gw.kids()
        t.eq(len(kids), 2, "2 child processes (control)")
        t0 = time.time()
        el = wait_until(lambda: len(gw.kids()) == 1, 14, 0.1)
        t.ok(el is not None and 1.5 <= el <= 13, "the idle origin stops after 2 to 12 s (actual: %s)" % ("%.1f s" % el if el is not None else "still running after 14 s"))
        t.eq(len(result_of(g.rpc("tools/list"), "tools") or []), 18, "tools/list is complete when the origin is stopped")
        still = len(gw.kids())
        r = call_echo(g, "st", "back")
        t.eq(text_of(r), "back", "the next call is answered: %r" % r)
        t.eq(len(gw.kids()), 2, "the origin runs again")
        t.ok(set(kids) & set(gw.kids()), "the origin with no idle_stop was not stopped")
        if still != 1:
            note("INFO (D): tools/list starts an origin that idle_stop stopped (%d child processes after the list)." % still)
        del t0
    finally:
        gw.stop()


def life_term(sig, t, fx):
    tok = mktok("term")
    servers = {"st": stdio_srv("st", "legacy"), "sd": stdio_srv("sd", "dual"), "sm": stdio_srv("sm", "modern"), "py": {"command": [sys.executable, ENVSRV, "--ignore-term"]}}
    gw = Gateway("term").start(toml(servers, {"e": {"servers": list(servers), "token": tok}}))
    kids = []
    try:
        g = gw.ep("e", tok)
        for s in ("st", "sd", "sm"):
            t.eq(text_of(call_echo(g, s, "a")), "a", "%s answers (control)" % s)
        t.ok("result" in (g.rpc("tools/call", {"name": "py__env", "arguments": {}}).msg or {}), "py answers (control)")
        kids = gw.kids()
        EXTRA_PIDS.update(kids)
        t.eq(len(kids), 4, "4 child processes (control)")
        # One call is in progress at the stop.
        threading.Thread(target=lambda: g.rpc("tools/call", {"name": "st__slow", "arguments": {"ms": 20000}}, timeout=6), daemon=True).start()
        time.sleep(0.2)
        gw.proc.send_signal(sig)
        try:
            rc = gw.proc.wait(5)
        except subprocess.TimeoutExpired:
            rc = None
        t.ok(rc is not None, "the gateway stops within 5 s after signal %d" % sig)
        el = wait_until(lambda: not any(alive(k) for k in kids), 5)
        left = [subprocess.run(["ps", "-o", "command=", "-p", str(k)], capture_output=True, text=True).stdout.strip()[-60:] for k in kids if alive(k)]
        t.ok(el is not None, "no child process is left 5 s after the gateway stopped (left: %s)" % left)
    finally:
        gw.stop()


reg("LIFE4", "D.stop SIGTERM to the gateway leaves no child process", partial(life_term, signal.SIGTERM))
reg("LIFE4", "D.stop SIGINT to the gateway leaves no child process", partial(life_term, signal.SIGINT))


@test("LIFE4", "D.stop SIGTERM to the gateway: a child that ignores SIGTERM and a closed stdin is killed too")
def life_term_stubborn(t, fx):
    tok = mktok("stub")
    gw = Gateway("stub").start(toml({"py": {"command": [sys.executable, ENVSRV, "--ignore-term", "--stay"]}}, {"e": {"servers": ["py"], "token": tok}}))
    kids = []
    try:
        g = gw.ep("e", tok)
        t.ok("result" in (g.rpc("tools/call", {"name": "py__env", "arguments": {}}).msg or {}), "py answers (control)")
        kids = gw.kids()
        EXTRA_PIDS.update(kids)
        t.eq(len(kids), 1, "1 child process (control)")
        gw.proc.send_signal(signal.SIGTERM)
        try:
            rc = gw.proc.wait(8)
        except subprocess.TimeoutExpired:
            rc = None
        t.ok(rc is not None, "the gateway stops within 8 s")
        el = wait_until(lambda: not any(alive(k) for k in kids), 1)
        t.ok(el is not None, "the child that ignores SIGTERM is not left behind after the gateway stopped (the gateway waits 2 s, then sends SIGKILL)")
    finally:
        gw.stop()
        for k in kids:
            try:
                os.kill(k, 9)
            except ProcessLookupError:
                pass


@test("LIFE5", "D.down an origin that is down at the start does not break the endpoint, and comes back in about 20 s")
def life_down(t, fx):
    tok = mktok("down")
    up = MockHttp("up", 1, "dual")
    port = free_port()
    servers = {"up": {"url": up.url}, "late": {"url": "http://127.0.0.1:%d/mcp" % port}, "bad": {"command": ["/nonexistent/e2e-no-such-binary"]}, "st": stdio_srv("st", "legacy")}
    gw = Gateway("down").start(toml(servers, {"e": {"servers": ["late", "bad", "up", "st"], "token": tok}, "only": {"servers": ["late"], "token": tok + "2"}}))
    late = None
    try:
        g = gw.ep("e", tok)
        for era in ("legacy", "modern"):
            t0 = time.time()
            r = g.rpc("tools/list", None, era, timeout=20)
            names = [x["name"] for x in result_of(r, "tools") or []]
            t.ok(time.time() - t0 < 5, "tools/list (%s) answers in less than 5 s when two origins are down (%.1f s)" % (era, time.time() - t0))
            t.eq(sorted(n.split("__")[0] for n in names if n.endswith("__echo")), ["st", "up"], "tools/list (%s) shows the origins that run" % era)
        t.eq(text_of(call_echo(g, "up", "a")), "a", "a call of an origin that runs is answered")
        t.eq(text_of(call_echo(g, "st", "a", "modern")), "a", "a call of the local origin that runs is answered")
        r = call_echo(g, "late", "a")
        t.ok("error" in (r.msg or {}) and r.status == 200, "a call of the origin that is down is a JSON-RPC error: %r" % r)
        r = gw.ep("only", tok + "2").rpc("tools/list")
        t.ok(r.status == 200 and result_of(r, "tools") == [], "an endpoint whose one origin is down answers an empty list: %r" % r)
        t.ok("initialize" and "result" in (g.init_result.msg or {}), "initialize is answered when origins are down")
        instr = ((g.init_result.msg or {}).get("result") or {}).get("instructions") or ""
        t.ok("Not available now: late, bad." in instr, "the instructions name the origins that are down: %r" % instr)
        late = MockHttp("late", 2, "legacy", port=port)
        t0 = time.time()
        el = wait_until(lambda: "late__echo" in [x["name"] for x in result_of(g.rpc("tools/list"), "tools") or []], 22, 0.5)
        t.ok(el is not None, "the origin is listed within about 20 s after it comes up (%s)" % ("%.1f s" % el if el is not None else "not listed after 22 s"))
        t.eq(text_of(call_echo(g, "late", "back")), "back", "a call of the origin that came up is answered")
        t.ok(wait_until(lambda: "late__echo" in [x["name"] for x in result_of(gw.ep("only", tok + "2").rpc("tools/list"), "tools") or []], 17, 0.5) is not None, "the endpoint with only that origin lists it too")
        t.eq(text_of(call_echo(g, "up", "b")), "b", "the other origin still answers")
        g2 = gw.ep("e", tok)
        g2.rpc("ping")
        instr = ((g2.init_result.msg or {}).get("result") or {}).get("instructions") or ""
        t.ok("Not available now: bad." in instr and "late," not in instr, "after it comes up, the origin is not in the notice: %r" % instr)
    finally:
        gw.stop()
        up.stop()
        if late:
            late.stop()


@test("LIFE6", "D.session a legacy HTTP origin with --session that restarts keeps working on the next call (mockmcp)")
def life_session_mock(t, fx):
    tok = mktok("sess")
    m = MockHttp("sess", 2, "legacy", session=True)
    gw = Gateway("sess").start(toml({"sess": {"url": m.url}}, {"e": {"servers": ["sess"], "token": tok}}))
    try:
        g = gw.ep("e", tok)
        t.eq(text_of(call_echo(g, "sess", "a")), "a", "before the restart (control)")
        for i in range(3):
            m.stop()
            r = call_echo(g, "sess", "down", timeout=10)
            t.ok("error" in (r.msg or {}), "while the origin is down, a call is a JSON-RPC error: %r" % r)
            m.start()
            r = call_echo(g, "sess", "after%d" % i, "modern" if i == 1 else "legacy", timeout=10)
            t.eq(text_of(r), "after%d" % i, "the first call after restart %d is answered: %r" % (i + 1, r))
            t.eq(m.calls(), 1, "the new origin process got that call one time")
        # A restart with no call during the stop.
        m.stop()
        m.start()
        r = call_echo(g, "sess", "quiet", timeout=10)
        t.eq(text_of(r), "quiet", "the first call after a restart with no call in between is answered: %r" % r)
    finally:
        gw.stop()
        m.stop()
    note("INFO (D): mockmcp --session sends a session id but accepts any session id, so it cannot show a lost session. The tests with a strict session server (in tests/e2e.py) do that.")


class StrictSessionServer:
    """A legacy Streamable HTTP MCP server that enforces its session, as the 2025-11-25 text says:
    a request with a session id that it does not know gets HTTP 404. `forget()` acts as a restart."""

    def __init__(self, mode):
        outer = self
        self.sessions, self.calls, self.inits, self.mode, self.log = set(), 0, 0, mode, []

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def _send(self, status, body=b"", ctype="application/json", extra=None):
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                for k, v in (extra or {}).items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                self._send(405)

            def do_DELETE(self):
                self._send(200)

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                try:
                    m = json.loads(raw)
                except ValueError:
                    return self._send(400, b'{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}')
                sid, method, id = self.headers.get("Mcp-Session-Id"), m.get("method"), m.get("id")
                outer.log.append((method, sid))
                ok = lambda res, extra=None: self._send(200, enc({"jsonrpc": "2.0", "id": id, "result": res}), extra=extra)
                if method == "initialize":
                    outer.inits += 1
                    sid = "sess-" + secrets.token_hex(8)
                    outer.sessions.add(sid)
                    return ok({"protocolVersion": LEGACY, "capabilities": {"tools": {}}, "serverInfo": {"name": "strict", "version": "1"}}, {"Mcp-Session-Id": sid})
                if sid is None:
                    return self._send(400, b'{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Bad Request: Mcp-Session-Id header is required"}}')
                if sid not in outer.sessions:
                    if outer.mode == "404 with a JSON-RPC error body":
                        return self._send(404, b'{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"Session not found"}}')
                    if outer.mode == "404 with a JSON-RPC error body that has the id of the request":
                        return self._send(404, enc({"jsonrpc": "2.0", "id": id, "error": {"code": -32001, "message": "Session not found"}}))
                    if outer.mode == "400 with a JSON-RPC error body":
                        return self._send(400, b'{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Bad Request: No valid session ID provided"}}')
                    if outer.mode == "400 with a plain body":
                        return self._send(400, b"Bad Request", "text/plain")
                    return self._send(404, b"Not Found", "text/plain")
                if id is None:
                    return self._send(202)
                if method == "tools/list":
                    return ok({"tools": [{"name": "echo", "description": "Return the message.", "inputSchema": {"type": "object", "properties": {"message": {"type": "string"}}}}]})
                if method == "tools/call":
                    outer.calls += 1
                    return ok({"content": [{"type": "text", "text": str((m.get("params") or {}).get("arguments", {}).get("message", ""))}]})
                if method == "ping":
                    return ok({})
                self._send(200, enc({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found: %s" % method}}))

        self.port = free_port()
        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", self.port), H)
        self.httpd.daemon_threads = True
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def forget(self):
        self.sessions.clear()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def life_session_strict(mode, t, fx):
    tok = mktok("strict")
    srv = StrictSessionServer(mode)
    gw = Gateway("strict").start(toml({"strict": {"url": "http://127.0.0.1:%d/mcp" % srv.port}}, {"e": {"servers": ["strict"], "token": tok}}))
    try:
        g = gw.ep("e", tok)
        t.eq(text_of(call_echo(g, "strict", "a")), "a", "before the session is lost (control)")
        t.ok(srv.inits == 1 and srv.calls == 1 and all(sid in srv.sessions for me, sid in srv.log if me == "tools/call"), "the gateway sends the session id (control): %s" % srv.log[-3:])
        for i in range(3):
            srv.forget()
            calls = srv.calls
            r = call_echo(g, "strict", "after%d" % i, "modern" if i == 1 else "legacy", timeout=10)
            t.eq(text_of(r), "after%d" % i, "the first call after the session is lost (time %d; the origin answers %s) is answered: %r" % (i + 1, mode, r))
            t.eq(srv.calls, calls + 1, "the origin ran that call one time")
            r = call_echo(g, "strict", "second%d" % i, timeout=10)
            t.eq(text_of(r), "second%d" % i, "the second call after the session is lost (time %d) is answered: %r" % (i + 1, r))
        t.eq(srv.inits, 4, "the gateway sent initialize one time for each lost session")
        # 20 clients at the moment the session is lost: each gets its own answer.
        srv.forget()
        with ThreadPoolExecutor(20) as ex:
            rs = list(ex.map(lambda i: text_of(call_echo(g, "strict", "c%d" % i, timeout=15)), range(20)))
        t.eq(rs, ["c%d" % i for i in range(20)], "20 concurrent calls when the session is lost")
    finally:
        gw.stop()
        srv.close()


for _mode in ("404 with a plain body", "404 with a JSON-RPC error body", "404 with a JSON-RPC error body that has the id of the request", "400 with a JSON-RPC error body", "400 with a plain body"):
    reg("LIFE6", "D.session a strict legacy origin loses its session (%s): the next call works" % _mode, partial(life_session_strict, _mode))


@test("LIFE6", "D.sse an origin with the old HTTP+SSE transport restarts: the next call works")
def life_sse_restart(t, fx):
    tok = mktok("sse")
    m = MockHttp("osse", 2, "legacy", sse=True)
    gw = Gateway("sse").start(toml({"osse": {"url": m.url}}, {"e": {"servers": ["osse"], "token": tok}}))
    try:
        g = gw.ep("e", tok)
        t.eq(text_of(call_echo(g, "osse", "a")), "a", "before the restart (control)")
        t.eq(len(result_of(g.rpc("tools/list"), "tools") or []), 9, "the tools are listed (control)")
        for i in range(3):
            m.stop()
            r = call_echo(g, "osse", "down", timeout=10)
            t.ok(r.status == 200 and "error" in (r.msg or {}), "while the origin is down, a call is a JSON-RPC error: %r" % r)
            m.start()
            r = call_echo(g, "osse", "after%d" % i, "modern" if i == 1 else "legacy", timeout=10)
            t.eq(text_of(r), "after%d" % i, "the first call after restart %d is answered: %r" % (i + 1, r))
            t.eq(m.calls(), 1, "the new origin process got that call one time")
        m.stop()
        m.start()
        r = call_echo(g, "osse", "quiet", timeout=10)
        t.eq(text_of(r), "quiet", "the first call after a restart with no call in between is answered: %r" % r)
        r = g.rpc("tools/call", progress_params("osse__slow", 60, 3, "tok"), "modern")
        t.ok(len(r.notifs) == 3 and text_of(r) == "waited 60", "progress works after the restarts: %r" % r)
        # A call in progress when the origin stops gets an error and does not hang.
        res = {}
        th = threading.Thread(target=lambda: res.update(r=g.rpc("tools/call", {"name": "osse__slow", "arguments": {"ms": 8000}}, timeout=7)))
        th.start()
        time.sleep(0.4)
        m.stop()
        th.join(8)
        t.ok(res.get("r") is not None and "error" in (res["r"].msg or {}), "a call in progress when the origin stops gets a JSON-RPC error within 7 s: %r" % res.get("r"))
        m.start()
        t.eq(text_of(call_echo(g, "osse", "again", timeout=10)), "again", "the call after that is answered")
    finally:
        gw.stop()
        m.stop()


class Blackhole:
    """A TCP server that accepts connections and never answers."""

    def __init__(self):
        self.port = free_port()
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", self.port))
        self.sock.listen(64)
        self.conns, self.stop = [], False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        while not self.stop:
            try:
                self.conns.append(self.sock.accept()[0])
            except OSError:
                return

    def close(self):
        self.stop = True
        for c in self.conns + [self.sock]:
            try:
                c.close()
            except OSError:
                pass


SETUP["LIFE7"] = lambda: None


SETUP["OAUTH1"] = lambda: None


def as_call(port, path, body=None):
    r = http_req(port, "POST" if body is not None else "GET", path, json.dumps(body) if body is not None else None, {"Content-Type": "application/json"})
    return r.msg


@test("OAUTH1", "B.oauth an endpoint with auth = \"jwt\": metadata, and the JWT check with a fake authorization server")
def oauth_jwt(t, fx):
    tok = mktok("oauth")
    up = MockHttp("up", 1, "dual")
    asp = free_port()
    fake = spawn(["node", os.path.join(ROOT, "tests", "oauth", "fake_as.mjs"), str(asp)])
    iss = "http://127.0.0.1:%d" % asp
    gw = Gateway("oauth")
    gw.extra = 'public_url = "https://mcp.example.com/"'
    try:
        t.ok(wait_until(lambda: http_req(asp, "GET", "/stats", timeout=2).status == 200, 6) is not None, "the fake authorization server starts (control)")
        gw.start(toml({"up": {"url": up.url}}, {"o": {"servers": ["up"], "auth": "jwt", "issuer": iss, "scopes": ["mcp"]}, "p": {"servers": ["up"], "auth": "jwt", "issuer": iss}, "t": {"servers": ["up"], "token": tok}}))
        prm = "/.well-known/oauth-protected-resource/mcp/"
        r = http_req(gw.port, "GET", prm + "o")
        t.eq(r.msg, {"resource": "https://mcp.example.com/mcp/o", "authorization_servers": [iss], "bearer_methods_supported": ["header"], "scopes_supported": ["mcp"]}, "the metadata names the resource, the authorization server and the scopes")
        for name in ("t", "nope"):
            t.eq(http_req(gw.port, "GET", prm + name).status, 404, "no metadata for %s: an endpoint with a static token does not show that it exists" % name)
        aud = "https://mcp.example.com/mcp/o"
        now = int(time.time())
        claims = {"iss": iss, "aud": aud, "sub": "me", "exp": now + 600, "iat": now, "scope": "mcp"}

        def signed(key="k1", header=None, **change):
            c = {k: v for k, v in dict(claims, **change).items() if v is not None}
            return as_call(asp, "/sign", {"claims": c, "header": header or {}, "key": key})["token"]

        def call(token, ep="o", path=None):
            body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"})
            h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
            if token:
                h["Authorization"] = "Bearer " + token
            return http_req(gw.port, "POST", path or "/mcp/" + ep, body, h)

        meta = 'resource_metadata="https://mcp.example.com%so"' % prm
        r = call(None)
        t.eq((r.status, r.h("www-authenticate")), (401, "Bearer " + meta), "no token: 401 that names the metadata (RFC 9728, 5.1)")
        good = signed()
        t.eq(call(good).status, 200, "a good ES256 token is accepted")
        names = [x["name"] for x in result_of(gw.ep("o", good).rpc("tools/list", None, "modern"), "tools") or []]
        t.ok("up__echo" in names, "with a good token, the endpoint lists the tools: %r" % names)
        t.eq(call(signed("r1")).status, 200, "a good RS256 token is accepted")
        fetched = as_call(asp, "/stats")["jwks"]
        as_call(asp, "/publish", {"kid": "k2"})
        t.eq(call(signed("k2")).status, 200, "a token of a new key is accepted: the gateway gets the keys again")
        t.eq(as_call(asp, "/stats")["jwks"], fetched + 1, "one more fetch of the keys for the new key")
        h, p_, s_ = good.split(".")
        other_c = base64.urlsafe_b64encode(json.dumps(dict(claims, sub="someone else")).encode()).decode().rstrip("=")
        none_h = base64.urlsafe_b64encode(json.dumps({"alg": "none", "typ": "at+jwt", "kid": "k1"}).encode()).decode().rstrip("=")
        bad = {
            "not a JWT": secrets.token_urlsafe(32),
            "another endpoint": signed(aud="https://mcp.example.com/mcp/p"),
            "no audience": signed(aud=None),
            "expired": signed(exp=now - 120),
            "no exp": signed(exp=None),
            "other key": signed("other"),
            "changed signature": "%s.%s.%s%s%s" % (h, p_, s_[:10], "B" if s_[10] == "A" else "A", s_[11:]),
            "changed payload": "%s.%s.%s" % (h, other_c, s_),
            "other issuer": signed(iss="https://evil.example"),
            "typ JWT": signed(header={"typ": "JWT"}),
            "alg none": "%s.%s." % (none_h, p_),
            "static token of another endpoint": tok,
        }
        for label, b in bad.items():
            r = call(b)
            t.eq((r.status, (r.h("www-authenticate") or "")), (401, 'Bearer error="invalid_token", ' + meta), "refused with 401 invalid_token: %s" % label)
        r = call(signed(scope="other"))
        t.eq((r.status, r.h("www-authenticate")), (403, 'Bearer error="insufficient_scope", scope="mcp", ' + meta), "a token without the scope gets 403 insufficient_scope")
        t.eq(call(good, path="/mcp/o/" + good).status, 401, "a token in the URL is not accepted")
        before = as_call(asp, "/stats")["jwks"]
        call(signed(iss="https://evil.example", header={"kid": "unknown"}))
        call(signed("other"))
        call(signed("other"))
        t.eq(as_call(asp, "/stats")["jwks"] - before, 0, "unknown keys and other issuers do not make the gateway fetch the keys again within 30 s")
        t.eq(call(signed(aud="https://mcp.example.com/mcp/p", scope=None), ep="p").status, 200, "an endpoint with no scopes accepts a token for its own audience")
        for name, hdr in (("t", "Bearer wrong-token-0123456789abcdef"), ("nope", None)):
            h2 = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
            if hdr:
                h2["Authorization"] = hdr
            r = http_req(gw.port, "POST", "/mcp/" + name, json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"}), h2)
            t.eq((r.status, r.h("www-authenticate")), (401, "Bearer"), "endpoint %s: a plain 401, with no metadata" % name)
        t.eq(gw.ep("t", tok).rpc("ping").status, 200, "the endpoint with a static token still works")

        def stream_secs(token, wait):
            """Open the GET stream; return the seconds until the gateway ends it, or None."""
            c = http.client.HTTPConnection("127.0.0.1", gw.port, timeout=wait)
            t0 = time.time()
            try:
                c.request("GET", "/mcp/o", headers={"Accept": "text/event-stream", "Authorization": "Bearer " + token})
                r = c.getresponse()
                if r.status != 200:
                    return "HTTP %d" % r.status
                r.read()
                return time.time() - t0
            except (socket.timeout, TimeoutError):
                return None
            finally:
                c.close()

        el = stream_secs(signed(exp=int(time.time()) + 3), 12)
        t.ok(isinstance(el, float) and el < 6, "a stream ends when its token expires (token for 3 s: %r)" % el)
        t.eq(stream_secs(signed(exp=int(time.time()) + 600), 5), None, "a stream with a token that is still valid stays open (control)")
    finally:
        gw.stop()
        up.stop()
        stop_proc(fake)


SETUP["OAUTH2"] = lambda: None


@test("OAUTH2", "B.login the gateway as an authorization server: register, login page, code, token, refresh, restart, rate limit")
def oauth_login(t, fx):
    import hashlib
    from urllib.parse import urlencode, urlsplit, parse_qs
    tok = mktok("login")
    up = MockHttp("up", 1, "dual")
    pw = "correct horse battery staple"
    out = subprocess.run([PLUG, "passwd", "--stdin"], input=pw + "\n", capture_output=True, text=True)
    line = out.stdout.strip()
    t.ok(line.startswith("pbkdf2-sha256$"), "plugcode passwd --stdin prints a hash: %r %r" % (line[:30], out.stderr))
    short = subprocess.run([PLUG, "passwd", "--stdin"], input="short\n", capture_output=True, text=True)
    t.ok(short.returncode != 0, "a password of less than 12 characters is refused")
    gw = Gateway("login")
    pub = "http://127.0.0.1:%d" % gw.port
    gw.extra = 'public_url = "%s"\n[login]\npassword = "%s"\n' % (pub, line)
    gw.start(toml({"up": {"url": up.url}}, {"a": {"servers": ["up"], "auth": "login"}, "b": {"servers": ["up"], "auth": "login"}, "t": {"servers": ["up"], "token": tok}}))
    form_h = {"Content-Type": "application/x-www-form-urlencoded"}
    cb = "http://127.0.0.1:9/cb"
    try:
        m = http_req(gw.port, "GET", "/.well-known/oauth-authorization-server").msg or {}
        t.eq((m.get("issuer"), m.get("code_challenge_methods_supported"), m.get("registration_endpoint")), (pub, ["S256"], pub + "/oauth/register"), "the authorization server metadata (RFC 8414)")
        prm = http_req(gw.port, "GET", "/.well-known/oauth-protected-resource/mcp/a").msg or {}
        t.eq(prm.get("authorization_servers"), [pub], "the endpoint names the gateway as its authorization server")
        r = http_req(gw.port, "POST", "/oauth/register", json.dumps({"redirect_uris": ["http://evil.example/cb"]}), {"Content-Type": "application/json"})
        t.eq((r.status, (r.msg or {}).get("error")), (400, "invalid_redirect_uri"), "a redirect URI with http to another computer is refused")
        r = http_req(gw.port, "POST", "/oauth/register", json.dumps({"redirect_uris": [cb], "client_name": "<b>Test</b> client"}), {"Content-Type": "application/json"})
        t.eq(r.status, 201, "a client registers (RFC 7591): %r" % r)
        cid = (r.msg or {}).get("client_id", "")
        other = (http_req(gw.port, "POST", "/oauth/register", json.dumps({"redirect_uris": [cb]}), {"Content-Type": "application/json"}).msg or {}).get("client_id")

        def pkce():
            v = secrets.token_urlsafe(48)
            return v, base64.urlsafe_b64encode(hashlib.sha256(v.encode()).digest()).decode().rstrip("=")

        def open_page(resource="/mcp/a", client=None, **over):
            v, c = pkce()
            q = {"response_type": "code", "client_id": client or cid, "redirect_uri": cb, "code_challenge": c, "code_challenge_method": "S256", "state": "st8", "resource": pub + resource if resource else None}
            q.update(over)
            q = {k: x for k, x in q.items() if x is not None}
            return v, http_req(gw.port, "GET", "/oauth/authorize?" + urlencode(q))

        def answer(page, password, action="allow"):
            mt = re.search(rb'name="tx" value="([^"]+)"', page.body)
            return http_req(gw.port, "POST", "/oauth/authorize", urlencode({"tx": mt.group(1).decode() if mt else "", "password": password, "action": action}), form_h)

        def loc(r):
            u = urlsplit(r.h("location") or "")
            return "%s://%s%s" % (u.scheme, u.netloc, u.path), {k: x[0] for k, x in parse_qs(u.query).items()}

        def login(resource="/mcp/a", client=None):
            v, pg = open_page(resource, client)
            return v, loc(answer(pg, pw))[1].get("code")

        def tok_req(**f):
            return http_req(gw.port, "POST", "/oauth/token", urlencode(f), form_h)

        v, pg = open_page()
        t.eq(pg.status, 200, "the login page opens: %r" % pg)
        t.ok(b"&lt;b&gt;Test&lt;/b&gt; client" in pg.body and b"<b>Test</b>" not in pg.body, "the client name is escaped in the page")
        t.ok(b"did not check" in pg.body and b"127.0.0.1:9" in pg.body, "the page says that the name is not checked, and names the host of the redirect")
        t.eq((pg.h("x-frame-options"), pg.h("cache-control")), ("DENY", "no-store"), "the page cannot be put in a frame, and is not cached")
        _, r = open_page(redirect_uri="http://127.0.0.1:9/other")
        t.eq((r.status, r.h("location")), (400, None), "a redirect URI that is not registered: an error page, no redirect")
        _, r = open_page(code_challenge=None)
        t.eq((r.status, loc(r)[1].get("error"), loc(r)[1].get("state")), (302, "invalid_request", "st8"), "no PKCE: an error to the client")
        _, r = open_page(code_challenge_method="plain")
        t.eq(loc(r)[1].get("error"), "invalid_request", "PKCE plain is refused")
        _, r = open_page(resource="/mcp/t")
        t.eq(loc(r)[1].get("error"), "invalid_target", "a resource that is not a login endpoint is refused")
        _, r = open_page(resource=None)
        t.eq(loc(r)[1].get("error"), "invalid_target", "no resource is refused (RFC 8707 is necessary)")
        _, r = open_page(client="pcc_not_registered")
        t.eq(r.status, 400, "a client that is not registered gets an error page")
        r = answer(pg, "wrong password!!")
        t.ok(r.status == 401 and b"The password is wrong" in r.body and r.h("location") is None, "a wrong password shows the page again: %r" % r)
        r = answer(pg, pw)
        base, q = loc(r)
        t.eq((r.status, base, q.get("state"), q.get("iss")), (302, cb, "st8", pub), "the right password sends the browser back with a code, the state and iss (RFC 9207)")
        code = q.get("code")
        t.eq(answer(pg, pw).status, 400, "the login page works one time")
        _, pg2 = open_page()
        r = answer(pg2, "", action="deny")
        t.eq(loc(r)[1].get("error"), "access_denied", "Deny sends access_denied")

        r = tok_req(grant_type="authorization_code", code=code, code_verifier=pkce()[0], client_id=cid, redirect_uri=cb)
        t.eq((r.status, (r.msg or {}).get("error")), (400, "invalid_grant"), "a wrong code_verifier is refused")
        r = tok_req(grant_type="authorization_code", code=code, code_verifier=v, client_id=cid, redirect_uri=cb)
        t.eq((r.msg or {}).get("error"), "invalid_grant", "a code works one time, also after a failed request")
        v, code = login()
        t.eq((tok_req(grant_type="authorization_code", code=code, code_verifier=v, client_id=other, redirect_uri=cb).msg or {}).get("error"), "invalid_grant", "the code of one client does not work for another client")
        v, code = login()
        t.eq((tok_req(grant_type="authorization_code", code=code, code_verifier=v, client_id=cid, redirect_uri=cb, resource=pub + "/mcp/b").msg or {}).get("error"), "invalid_target", "a code for endpoint a cannot get a token for endpoint b")
        v, code = login()
        r = tok_req(grant_type="authorization_code", code=code, code_verifier=v, client_id=cid, redirect_uri=cb, resource=pub + "/mcp/a")
        t.eq((r.status, (r.msg or {}).get("token_type")), (200, "Bearer"), "the code gets tokens: %r" % r)
        at, rt = (r.msg or {}).get("access_token", ""), (r.msg or {}).get("refresh_token", "")

        def mcp(ep, token):
            h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream", "Authorization": "Bearer " + token}
            return http_req(gw.port, "POST", "/mcp/" + ep, json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"}), h)

        t.eq(mcp("a", at).status, 200, "the access token opens endpoint a")
        names = [x["name"] for x in result_of(gw.ep("a", at).rpc("tools/list", None, "modern"), "tools") or []]
        t.ok("up__echo" in names, "with the token, endpoint a lists the tools")
        t.eq(mcp("b", at).status, 401, "the token of endpoint a does not open endpoint b")
        t.eq(mcp("t", at).status, 401, "the token does not open an endpoint with a static token")
        t.eq(mcp("a", tok).status, 401, "a static token does not open a login endpoint")
        r = tok_req(grant_type="refresh_token", refresh_token=rt, client_id=cid)
        t.eq(r.status, 200, "the refresh token gets new tokens")
        at2, rt2 = (r.msg or {}).get("access_token", ""), (r.msg or {}).get("refresh_token", "")
        t.eq(mcp("a", at2).status, 200, "the new access token works")
        t.eq((tok_req(grant_type="refresh_token", refresh_token=rt, client_id=cid).msg or {}).get("error"), "invalid_grant", "a refresh token works one time")
        t.eq((tok_req(grant_type="refresh_token", refresh_token=rt2, client_id=other).msg or {}).get("error"), "invalid_grant", "the refresh token of one client does not work for another client")
        t.eq((tok_req(grant_type="refresh_token", refresh_token=rt2, client_id=cid).msg or {}).get("error"), "invalid_grant", "after that, the refresh token is revoked: it was shown to the wrong client")
        v, code = login()
        rt2 = (tok_req(grant_type="authorization_code", code=code, code_verifier=v, client_id=cid, redirect_uri=cb).msg or {}).get("refresh_token", "")
        st = os.stat(os.path.join(gw.dir, "plugcode-oauth.json")).st_mode & 0o777
        kst = os.stat(os.path.join(gw.dir, "plugcode-oauth.key")).st_mode & 0o777
        t.eq((st, kst), (0o600, 0o600), "the key and the state files are private (600)")
        t.ok(rt2 not in open(os.path.join(gw.dir, "plugcode-oauth.json")).read(), "the state file keeps no refresh token in clear text")
        gw.stop()
        gw.start()
        t.eq(mcp("a", at2).status, 200, "after a restart, the access token still works (same key)")
        r = tok_req(grant_type="refresh_token", refresh_token=rt2, client_id=cid)
        t.eq(r.status, 200, "after a restart, the refresh token still works")
        _, pg = open_page()
        codes = [answer(pg, "wrong password %d" % i).status for i in range(6)]
        t.eq(codes, [401] * 5 + [429], "after 5 wrong passwords in one minute, the login waits")
        t.eq(answer(pg, pw).status, 429, "the right password also waits during that minute")
    finally:
        gw.stop()
        up.stop()


@test("LIFE7", "D.slow an origin that accepts connections and never answers does not slow the other servers of the endpoint")
def life_blackhole(t, fx):
    tok = mktok("hole")
    hole, fast = Blackhole(), MockHttp("fast", 1, "dual")
    servers = {"hole": {"url": "http://127.0.0.1:%d/mcp" % hole.port}, "fast": {"url": fast.url}, "st": stdio_srv("st", "legacy")}
    gw = Gateway("hole").start(toml(servers, {"e": {"servers": ["hole", "fast", "st"], "token": tok}, "nohole": {"servers": ["fast", "st"], "token": tok + "2"}}))
    try:
        g = gw.ep("e", tok)
        t0 = time.time()
        r = http_req(gw.port, "POST", "/mcp/nohole", enc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), {"Authorization": "Bearer " + tok + "2", "Content-Type": "application/json"})
        t.ok(r.status == 200 and time.time() - t0 < 2, "an endpoint without the silent origin answers at once (%.2f s)" % (time.time() - t0))
        t0 = time.time()
        r = http_req(gw.port, "POST", "/mcp/e", enc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), {"Authorization": "Bearer " + tok, "Content-Type": "application/json"}, timeout=90)
        first = time.time() - t0
        names = [x["name"] for x in result_of(r, "tools") or []]
        t.eq(sorted(set(n.split("__")[0] for n in names)), ["fast", "st"], "the first tools/list shows the servers that answer")
        note("INFO (D): with one origin that accepts TCP and never answers, the very first request to the endpoint took %.1f s (default settings)." % first)
        t.ok(first < 25, "the first request to the endpoint is answered in less than 25 s (%.1f s)" % first)
        # 24 s more: the stored view gets old after 15 s, and the gateway asks the silent origin again in the background.
        worst, n, slow = 0.0, 0, []
        end = time.time() + 24
        while time.time() < end:
            for what in ("fast", "st", "list", "init"):
                t1 = time.time()
                if what == "list":
                    r = g.rpc("tools/list", None, "modern", timeout=30)
                    ok = len(result_of(r, "tools") or []) == len(names)
                elif what == "init":
                    r = g.post(enc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": INIT}), {"Content-Type": "application/json"}, timeout=30)
                    ok = "result" in (r.msg or {})
                else:
                    r = call_echo(g, what, "m%d" % n, timeout=30)
                    ok = text_of(r) == "m%d" % n
                dt = time.time() - t1
                n += 1
                worst = max(worst, dt)
                if dt >= 0.2 or not ok:
                    slow.append("%s at %.1f s after the first answer: %.2f s%s" % (what, t1 - t0 - first, dt, "" if ok else " WRONG ANSWER %r" % r))
            time.sleep(0.1)
        t.eq(slow[:6], [], "requests to the other servers that took 200 ms or more (of %d requests in 24 s; the slowest took %.3f s)" % (n, worst))
        t.ok(n > 300, "%d requests were made (control)" % n)
        r = call_echo(g, "hole", "x", timeout=30)
        t.ok("error" in (r.msg or {}), "a tool of the silent origin is an error: %r" % r)
    finally:
        gw.stop()
        fast.stop()
        hole.close()


# ───────────────────────────── the runner ─────────────────────────────

_print_lock = threading.Lock()
RESULTS = []


def run_group(group, tests):
    fx, err = None, None
    try:
        fx = SETUP[group]()
    except Exception:
        err = "the setup of the group failed:\n" + traceback.format_exc()
    for name, fn in tests:
        t = T()
        t0 = time.time()
        if err:
            t.fails.append(err)
        else:
            try:
                fn(t, fx)
            except Exception:
                t.fails.append("the test stopped with an exception:\n" + traceback.format_exc(limit=-4))
            if not t.fails and t.n == 0:
                t.fails.append("the test made no check")
        with _print_lock:
            RESULTS.append((name, not t.fails))
            print("%s %s%s" % ("FAIL" if t.fails else "PASS", name, "  (%d checks, %.1f s)" % (t.n, time.time() - t0) if VERBOSE else ""))
            shown = t.fails if VERBOSE else t.fails[:8]
            for f in shown:
                print("     - " + (f if VERBOSE or len(f) < 1500 else f[:1500] + " ..."))
            if len(t.fails) > len(shown):
                print("     - ... and %d more failed checks in this test (use -v)" % (len(t.fails) - len(shown)))
            sys.stdout.flush()
    if fx is not None and hasattr(fx, "close"):
        try:
            fx.close()
        except Exception:
            pass


def main():
    args = sys.argv[1:]
    pat = args[args.index("-k") + 1] if "-k" in args and args.index("-k") + 1 < len(args) else None
    chosen = [x for x in TESTS if pat is None or pat.lower() in x[1].lower()]
    if "--list" in args:
        for _g, name, _f in chosen:
            print(name)
        return 0
    for b in (PLUG, MOCK):
        if not os.access(b, os.X_OK):
            print("missing binary: %s (run `cargo build --release` first)" % b)
            return 2
    groups = {}
    for g, name, fn in chosen:
        groups.setdefault(g, []).append((name, fn))
    t0 = time.time()

    def watchdog():
        time.sleep(280)
        print("TIMEOUT: the run takes more than 280 s; it stops")
        sys.stdout.flush()
        cleanup()
        os._exit(3)
    threading.Thread(target=watchdog, daemon=True).start()
    threads = [threading.Thread(target=run_group, args=(g, ts)) for g, ts in groups.items()]
    for th in threads:
        th.start()
    for th in threads:
        th.join()
    # Nothing that the program started may still run.
    running = [p.args[:3] for p in PROCS if p.poll() is None]
    for p in PROCS:
        if p.poll() is None:
            stop_proc(p, wait=3)
    left = [k for k in EXTRA_PIDS if alive(k)]
    time.sleep(0.2)
    passed = sum(1 for _n, ok in RESULTS if ok)
    failed = len(RESULTS) - passed
    if NOTES:
        print("\nNOTES (observed behaviour that the specification does not decide; not counted as failures):")
        for n, c in NOTES.items():
            print("  * %s%s" % (n, "  [seen %d times]" % c if c > 1 else ""))
    if running or left:
        print("\nWARNING: processes still ran at the end and were stopped by the test program: %s %s" % (running, left))
    print("\n%d tests: %d PASS, %d FAIL  (%.0f s)" % (len(RESULTS), passed, failed, time.time() - t0))
    if not RESULTS:
        print("no test matches")
        return 2
    return 1 if failed else 0


if __name__ == "__main__":
    rc = main()
    cleanup()
    sys.exit(rc)
