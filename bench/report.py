#!/usr/bin/env python3
"""Make bench/RESULTS.md from bench/results/results.json.

Usage: python3 bench/report.py

All numbers in the tables come from the JSON file. The text in bench/NOTES.md, when that
file is there, is put at the end without changes.
"""
import json, os

HERE = os.path.dirname(os.path.abspath(__file__))
OURS = "plugcode"


def num(x, digits=0):
    if x is None:
        return "–"
    return f"{x:,.{digits}f}"


def mb(kb):
    return None if kb is None else kb / 1024


def get(r, *path):
    for k in path:
        if not isinstance(r, dict) or k not in r:
            return None
        r = r[k]
    return r


def errors(r):
    return sum(get(r, k, "errors") or 0 for k in ("call_c1", "call_c32", "list_c1", "list_c32"))


# (label, how to read it, lower is better, digits)
METRICS = [
    ("Install size (MB)", lambda r: None if get(r, "size_bytes") is None else r["size_bytes"] / 1e6, True, 1),
    ("Start (ms)", lambda r: get(r, "start_ms"), True, 0),
    ("Idle memory, footprint (MB)", lambda r: mb(get(r, "idle_footprint_kb")), True, 1),
    ("Idle memory, RSS (MB)", lambda r: mb(get(r, "idle_rss_kb")), True, 1),
    ("Memory after load, footprint (MB)", lambda r: mb(get(r, "after_footprint_kb")), True, 1),
    ("Call, 1 client, p50 (µs)", lambda r: get(r, "call_c1", "p50_us"), True, 0),
    ("Call, 1 client, p99 (µs)", lambda r: get(r, "call_c1", "p99_us"), True, 0),
    ("Calls per second, 32 clients", lambda r: get(r, "call_c32", "rps"), False, 0),
    ("List, 1 client, p50 (µs)", lambda r: get(r, "list_c1", "p50_us"), True, 0),
    ("CPU for one call (µs)", lambda r: get(r, "call_c32", "cpu_us_per_req"), True, 0),
]


def main():
    d = json.load(open(os.path.join(HERE, "results", "results.json")))
    gws = sorted(d["gateways"], key=lambda r: (r["name"] != OURS, get(r, "idle_footprint_kb") or 0))
    ours = next(r for r in gws if r["name"] == OURS)
    direct = d.get("direct", {})
    out = []
    w = out.append
    w("# Benchmark results\n")
    w("This file is made by `python3 bench/report.py` from `bench/results/results.json`.")
    w("How the measurement is done, and how to do it again: [README.md](README.md).\n")
    w(f"- Machine: {d.get('machine')}")
    w(f"- Date: {d.get('date')}")
    w(f"- Runs for each gateway: {d.get('runs')} (each number is the median)")
    w(f"- Origin servers: 2 mock servers on loopback, protocol era `{d.get('origin_era')}`")
    w(f"- Direct call to an origin, no gateway: p50 {num(get(direct, 'call_c1', 'p50_us'))} µs, "
      f"{num(get(direct, 'call_c32', 'rps'))} calls per second with 32 clients\n")

    w("## All gateways\n")
    w("| Gateway | Version | Install size (MB) | Start (ms) | Idle footprint (MB) | Idle RSS (MB) | Tools shown | Processes | Call p50 (µs) | Call p99 (µs) | Calls/s, 32 clients | List p50 (µs) | CPU per call (µs) | Errors |")
    w("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for r in gws:
        name = f"**{r['name']}**" if r["name"] == OURS else r["name"]
        w(f"| {name} | {r.get('version', '')} | {num(METRICS[0][1](r), 1)} | {num(get(r, 'start_ms'))} | "
          f"{num(mb(get(r, 'idle_footprint_kb')), 1)} | {num(mb(get(r, 'idle_rss_kb')), 1)} | {get(r, 'tools_listed') or '–'} | {get(r, 'processes') or '–'} | {num(get(r, 'call_c1', 'p50_us'))} | "
          f"{num(get(r, 'call_c1', 'p99_us'))} | {num(get(r, 'call_c32', 'rps'))} | {num(get(r, 'list_c1', 'p50_us'))} | "
          f"{num(get(r, 'call_c32', 'cpu_us_per_req'))} | {errors(r)} |")
    w("")
    w("\"Errors\" is the number of wrong or missing answers in all load tests.\n")
    w("\"Install size\" is the executable. For a gateway that needs a runtime it is the")
    w("installation directory, and the runtime is not counted.")
    w("\"Footprint\" is the memory that the system charges to the process (`phys_footprint`).\n")

    w("## Added latency\n")
    w("The time that a gateway adds to one call: its p50 minus the p50 of a direct call.")
    w("A gateway is one more trip through the network, so it cannot add much less than the")
    w("time of one direct call.\n")
    base = get(direct, "call_c1", "p50_us")
    w("| Gateway | Added (µs) | Ratio to plugcode |")
    w("|---|---:|---:|")
    mine = None if base is None else (get(ours, "call_c1", "p50_us") or 0) - base
    for r in gws:
        p = get(r, "call_c1", "p50_us")
        if p is None or base is None:
            continue
        add = p - base
        ratio = "–" if not mine or mine <= 0 else f"{add / mine:.1f}x"
        w(f"| {r['name']} | {num(add)} | {'1.0x' if r['name'] == OURS else ratio} |")
    w("")

    if len(gws) > 1:
        w("## Ratio of each gateway to plugcode\n")
        w("A number above 1 means that plugcode is better by that factor. **Bold** is 10 or more.\n")
        w("| Gateway | " + " | ".join(m[0] for m in METRICS) + " |")
        w("|---|" + "---:|" * len(METRICS))
        for r in gws:
            if r["name"] == OURS:
                continue
            cells = []
            for _, f, lower, _ in METRICS:
                a, b = f(r), f(ours)
                if not a or not b:
                    cells.append("–")
                    continue
                x = a / b if lower else b / a
                cells.append(f"**{x:.0f}x**" if x >= 10 else f"{x:.1f}x")
            w(f"| {r['name']} | " + " | ".join(cells) + " |")
        w("")

    w("## Notes for each gateway\n")
    for r in gws:
        if r.get("notes"):
            w(f"- **{r['name']}**: {r['notes']}")
    w("")
    notes = os.path.join(HERE, "NOTES.md")
    if os.path.exists(notes):
        w(open(notes).read().rstrip() + "\n")
    open(os.path.join(HERE, "RESULTS.md"), "w").write("\n".join(out))
    print("wrote bench/RESULTS.md")


if __name__ == "__main__":
    main()
