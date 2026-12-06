#!/usr/bin/env python3
"""Side-by-side benchmark of MCP gateways. Python 3 standard library only.

    python3 bench/run.py [--runs 3] [--only name,name] [--quick]

Every gateway proxies the same two origin servers (mockmcp on 9101 and 9102) and gets
the same requests from the same load generator (mcpbench). The script measures, per
gateway: size on disk, start time, memory (idle, under load, after load), added latency,
CPU time per call, and throughput. It writes bench/results/results.json and
bench/RESULTS.md. A gateway is described by <dir>/info.json and started by <dir>/start.sh.
"""
import argparse, json, os, signal, statistics, subprocess, sys, time, urllib.request, urllib.error

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rusage import rusage

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
BIN = os.path.join(ROOT, "target", "release")
ORIGINS = [(9101, "alpha"), (9102, "beta")]


def sh(cmd):
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


def pids(pattern):
    out = sh(f"pgrep -f -- {json.dumps(pattern)}")
    return [int(p) for p in out.split() if p.isdigit() and int(p) != os.getpid()]


def tree(pattern):
    """The processes that match the pattern, and all their descendants."""
    found = set(pids(pattern))
    table = [l.split() for l in sh("ps -axo pid=,ppid=").splitlines()]
    grew = True
    while grew:
        grew = False
        for pid, ppid in table:
            if int(ppid) in found and int(pid) not in found:
                found.add(int(pid))
                grew = True
    return sorted(found)


def usage(pattern):
    """Exact numbers for the process tree: memory now, and CPU time used until now."""
    total = {"rss_kb": 0, "footprint_kb": 0, "user_s": 0.0, "system_s": 0.0, "processes": 0}
    for p in tree(pattern):
        u = rusage(p)
        if u:
            for k in u:
                total[k] += u[k]
            total["processes"] += 1
    return total


def rss_kb(pattern):
    return usage(pattern)["rss_kb"]


def kill(pattern):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        ps = tree(pattern)
        if not ps:
            return
        for p in ps:
            try:
                os.kill(p, sig)
            except ProcessLookupError:
                pass
        time.sleep(0.4)


def post(url, body, headers, timeout=5):
    h = {"content-type": "application/json", "accept": "application/json, text/event-stream"}
    h.update(headers)
    req = urllib.request.Request(url, data=json.dumps(body).encode(), headers=h, method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        text = r.read().decode()
        if r.headers.get("content-type", "").startswith("text/event-stream"):
            text = "".join(l[5:].strip() for l in text.splitlines() if l.startswith("data:"))
        return (json.loads(text) if text else None), r.headers


def handshake(info):
    """Do what the gateway needs before a call. Return the headers for later requests."""
    headers = dict(info.get("headers") or {})
    if info.get("needs_initialize") or info.get("session_header"):
        init = {"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}}}
        _, h = post(info["mcp_url"], init, headers)
        sid = h.get("mcp-session-id")
        if sid:
            headers["Mcp-Session-Id"] = sid
        headers["MCP-Protocol-Version"] = "2025-06-18"
        try:
            post(info["mcp_url"], {"jsonrpc": "2.0", "method": "notifications/initialized"}, headers)
        except Exception:
            pass
    return headers


def call_body(tool):
    return {"jsonrpc": "2.0", "id": "__ID__", "method": "tools/call", "params": {"name": tool, "arguments": {"message": "hello world"}}}


def wait_ready(info, deadline):
    """Wait until a tools/call through the gateway answers. Return the headers to use."""
    last = None
    while time.time() < deadline:
        try:
            headers = handshake(info)
            r, _ = post(info["mcp_url"], json.loads(json.dumps(call_body(info["alpha_echo_tool"])).replace('"__ID__"', "1")), headers, timeout=2)
            if r and "hello world" in json.dumps(r.get("result", {})):
                return headers
            last = r
        except Exception as e:
            last = e
        time.sleep(0.002)
    raise RuntimeError(f"not ready: {last}")


def wait_ports():
    """macOS has 16,384 ephemeral ports and keeps a closed one for 30 s (TIME_WAIT). A
    gateway that opens a connection for each call uses them all, and then it, and the
    gateway after it, get connect errors that are not their fault. Wait until they are free."""
    for _ in range(90):
        out = subprocess.run("netstat -anp tcp | grep -c TIME_WAIT", shell=True, capture_output=True, text=True).stdout.strip()
        if int(out or 0) < 500:
            return
        time.sleep(1)


def load(info, headers, body, expect, conc, seconds):
    wait_ports()
    # Each load worker has its own session and each request has its own id, as real clients do.
    needs_init = bool(info.get("needs_initialize") or info.get("session_header"))
    cmd = [os.path.join(BIN, "mcpbench"), "--url", info["mcp_url"], "--body", json.dumps(body).replace('"__ID__"', "__ID__"), "--expect", expect,
           "--concurrency", str(conc), "--duration", str(seconds), "--warmup", "1", "--init", "1" if needs_init else "0"]
    for k, v in (info.get("headers") or {}).items():
        cmd += ["--header", f"{k}: {v}"]
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True)
    peak = 0
    while p.poll() is None:
        if info.get("process_pattern"):
            peak = max(peak, rss_kb(info["process_pattern"]))
        time.sleep(0.25)
    out = json.loads(p.stdout.read())
    out["peak_rss_kb"] = peak
    return out


def size_bytes(info, d):
    if info.get("binary_size_bytes"):
        return int(info["binary_size_bytes"])
    b = info.get("binary")
    return os.path.getsize(os.path.join(d, b)) if b else 0


def start_origins(era):
    kill("mockmcp http 910")
    procs = [subprocess.Popen([os.path.join(BIN, "mockmcp"), "http", str(port), "--name", name, "--tools", "20", "--era", era],
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) for port, name in ORIGINS]
    time.sleep(0.3)
    return procs


def bench_one(d, info, quick, era):
    pat = info["process_pattern"]
    kill(pat)
    origins = start_origins(era)
    r = {"name": info["name"], "version": info.get("version", ""), "language": info.get("language", ""), "size_bytes": size_bytes(info, d)}
    log = open(os.path.join(HERE, "results", info["name"] + ".log"), "w")
    t0 = time.time()
    proc = subprocess.Popen(["/bin/sh", os.path.join(d, "start.sh")], stdout=log, stderr=log, cwd=d, start_new_session=True)
    try:
        headers = wait_ready(info, t0 + 90)
        r["start_ms"] = round((time.time() - t0) * 1000, 1)
        tl, _ = post(info["mcp_url"], {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, headers)
        r["tools_listed"] = len((tl or {}).get("result", {}).get("tools", []))
        # Memory is not stable in the first seconds (some gateways give memory back,
        # others still load), so wait 20 s.
        time.sleep(2 if quick else 20)
        u = usage(pat)
        r["idle_rss_kb"], r["idle_footprint_kb"], r["processes"] = u["rss_kb"], u["footprint_kb"], u["processes"]
        secs = 3 if quick else 8
        for label, body, expect, conc in [
            ("call_c1", call_body(info["alpha_echo_tool"]), "hello world", 1),
            ("call_c32", call_body(info["alpha_echo_tool"]), "hello world", 32),
            ("list_c1", {"jsonrpc": "2.0", "id": "__ID__", "method": "tools/list"}, "inputSchema", 1),
            ("list_c32", {"jsonrpc": "2.0", "id": "__ID__", "method": "tools/list"}, "inputSchema", 32),
        ]:
            try:
                headers = handshake(info)
            except Exception:
                pass
            u0 = usage(pat)
            out = load(info, headers, body, expect, conc, secs)
            u1 = usage(pat)
            # The warm-up second of the load generator is in the CPU time, so it is in the
            # request count too.
            n = max(1, (out["ok"] + out["errors"]) * (secs + 1) / secs)
            out["cpu_user_us_per_req"] = round((u1["user_s"] - u0["user_s"]) * 1e6 / n, 1)
            out["cpu_sys_us_per_req"] = round((u1["system_s"] - u0["system_s"]) * 1e6 / n, 1)
            out["cpu_us_per_req"] = round(out["cpu_user_us_per_req"] + out["cpu_sys_us_per_req"], 1)
            r[label] = out
        time.sleep(2 if quick else 6)
        u = usage(pat)
        r["after_rss_kb"], r["after_footprint_kb"] = u["rss_kb"], u["footprint_kb"]
    except Exception as e:
        r["error"] = str(e)
    finally:
        kill(pat)
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except Exception:
            pass
        for o in origins:
            o.kill()
        log.close()
    return r


def bench_direct(quick, era):
    origins = start_origins(era)
    info = {"name": "direct", "mcp_url": "http://127.0.0.1:9101/mcp", "alpha_echo_tool": "echo"}
    secs = 3 if quick else 8
    r = {"name": "direct (no gateway)"}
    pid = subprocess.run(["pgrep", "-f", "mockmcp http 9101"], capture_output=True, text=True).stdout.split()[0]
    for label, body, expect, conc in [("call_c1", call_body("echo"), "hello world", 1), ("call_c32", call_body("echo"), "hello world", 32),
                                      ("list_c1", {"jsonrpc": "2.0", "id": "__ID__", "method": "tools/list"}, "inputSchema", 1),
                                      ("list_c32", {"jsonrpc": "2.0", "id": "__ID__", "method": "tools/list"}, "inputSchema", 32)]:
        u0 = rusage(pid)
        r[label] = load(info, {}, body, expect, conc, secs)
        u1 = rusage(pid)
        # The CPU that the origin uses for one request: the floor for a program that reads
        # one HTTP request and writes one answer.
        n = max(1, r[label]["ok"] * (secs + 1) / secs)
        r[label]["cpu_us_per_req"] = round((u1["user_s"] + u1["system_s"] - u0["user_s"] - u0["system_s"]) * 1e6 / n, 1)
    for o in origins:
        o.kill()
    return r


def median_of(runs):
    """One result made of the median of each number over the runs."""
    def med(vals):
        vals = [v for v in vals if v is not None]
        if not vals:
            return None
        if isinstance(vals[0], dict):
            return {k: med([v.get(k) for v in vals]) for k in vals[0]}
        if isinstance(vals[0], (int, float)) and not isinstance(vals[0], bool):
            return statistics.median(vals)
        return vals[0]
    good = [r for r in runs if "error" not in r] or runs
    return med(good)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--only", default="")
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--era", default="legacy", help="the protocol era of the origin servers: legacy, modern or dual")
    a = ap.parse_args()
    dirs = [os.path.join(HERE, "plugcode")]
    comp = os.path.join(HERE, "competitors")
    if os.path.isdir(comp):
        dirs += sorted(os.path.join(comp, x) for x in os.listdir(comp) if os.path.exists(os.path.join(comp, x, "info.json")) and os.path.exists(os.path.join(comp, x, "start.sh")))
    targets = []
    for d in dirs:
        info = json.load(open(os.path.join(d, "info.json")))
        if not a.only or info["name"] in a.only.split(","):
            targets.append((d, info))
    results = {"machine": sh("sysctl -n machdep.cpu.brand_string") + ", " + sh("sysctl -n hw.ncpu") + " cores, macOS " + sh("sw_vers -productVersion"),
               "date": time.strftime("%Y-%m-%d %H:%M"), "runs": a.runs, "origin_era": a.era, "gateways": []}
    direct = [bench_direct(a.quick, a.era) for _ in range(a.runs)]
    results["direct"] = median_of(direct)
    for d, info in targets:
        runs = []
        for i in range(a.runs):
            r = bench_one(d, info, a.quick, a.era)
            print(f"{info['name']} run {i + 1}: " + (r.get("error") or f"start {r['start_ms']} ms, idle {r['idle_rss_kb']} KB, call c1 p50 {r['call_c1']['p50_us']} us, c32 {r['call_c32']['rps']:.0f} rps, errors {r['call_c32']['errors']}"), flush=True)
            runs.append(r)
            time.sleep(1)
        m = median_of(runs)
        m["all_runs"] = runs
        m["notes"] = info.get("notes", "")
        results["gateways"].append(m)
    json.dump(results, open(os.path.join(HERE, "results", "results.json"), "w"), indent=1)
    print("wrote bench/results/results.json")


if __name__ == "__main__":
    main()
