# Benchmark results

This file is made by `python3 bench/report.py` from `bench/results/results.json`.
How the measurement is done, and how to do it again: [README.md](README.md).

- Machine: Apple M1 Pro, 10 cores, macOS 27.2.1
- Date: 2026-12-06 00:02
- Runs for each gateway: 3 (each number is the median)
- Origin servers: 2 mock servers on loopback, protocol era `legacy`
- Direct call to an origin, no gateway: p50 42 µs, 78,044 calls per second with 32 clients

## All gateways

| Gateway | Version | Install size (MB) | Start (ms) | Idle footprint (MB) | Idle RSS (MB) | Tools shown | Processes | Call p50 (µs) | Call p99 (µs) | Calls/s, 32 clients | List p50 (µs) | CPU per call (µs) | Errors |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **plugcode** | 0.1.0 | 2.0 | 22 | 2.1 | 2.2 | 54 | 1 | 86 | 193 | 29,780 | 44 | 33 | 0 |

"Errors" is the number of wrong or missing answers in all load tests.

"Install size" is the executable. For a gateway that needs a runtime it is the
installation directory, and the runtime is not counted.
"Footprint" is the memory that the system charges to the process (`phys_footprint`).

## Added latency

The time that a gateway adds to one call: its p50 minus the p50 of a direct call.
A gateway is one more trip through the network, so it cannot add much less than the
time of one direct call.

| Gateway | Added (µs) | Ratio to plugcode |
|---|---:|---:|
| plugcode | 44 | 1.0x |

## Notes for each gateway

- **plugcode**: Default settings. Auth is on (it cannot be turned off for a non-loopback address).
