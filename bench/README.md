# The benchmark

The benchmark puts each gateway between the same load generator and the same two origin
servers, on one machine, and measures weight and speed. The results are in
[RESULTS.md](RESULTS.md).

## Run it

```sh
cargo build --release                    # plugcode, mockmcp, mcpbench
python3 bench/run.py --runs 3            # all gateways, about 15 minutes
python3 bench/report.py                  # writes bench/RESULTS.md
```

Options of `run.py`:

| Option | Meaning |
|---|---|
| `--runs N` | Do each gateway N times. Each number in the result is the median. |
| `--only a,b` | Only these gateways. |
| `--quick` | Short load tests. For a check of the harness, not for results. |
| `--era legacy\|modern\|dual` | The protocol era of the origin servers. Default: `legacy`, because all gateways speak it. |

Stop other heavy programs before a run. The latency numbers are in microseconds, and a
busy machine changes them.

## The parts

| Part | What it is |
|---|---|
| `mockmcp` | The origin server. It is deterministic. Two copies run, `alpha` and `beta`, with 27 tools each. |
| `mcpbench` | The load generator. Each worker has its own connection and its own session. Each request has a new id. It checks the text of each answer. |
| `run.py` | Starts and stops all parts, and reads memory and CPU time from the system. |
| `<gateway>/start.sh` | Starts one gateway in the foreground with a configuration for the two origins. |
| `<gateway>/info.json` | The URL, the headers, the tool names and a process pattern for that gateway. |

To measure another gateway with the same harness, make a directory for it in
`bench/competitors/` with a `start.sh` and an `info.json` (see `bench/plugcode/`). That
directory is not in the repository.

## What is measured

| Number | How |
|---|---|
| Install size | The executable. For a gateway that needs a runtime, the installation directory; the runtime is not counted. |
| Start | The time from the start of the process to the first correct `tools/list` answer. |
| Idle memory | `phys_footprint` and resident memory of all processes of the gateway, 20 seconds after start, from `proc_pid_rusage`. |
| Call latency | One client calls the tool `echo` of `alpha` again and again for 8 seconds. p50 and p99. |
| Calls per second | The same call from 32 clients at the same time. |
| List latency | `tools/list` from one client. |
| CPU for one call | User and system CPU time of the gateway processes during the 32-client test, divided by the number of calls. |
| Memory after load | Resident memory after all tests. |
| Errors | Answers that did not arrive or did not contain the expected text. |

## Rules for a fair comparison

- Each gateway runs alone. The origin servers start again for each gateway.
- Each gateway gets the configuration that its documentation recommends for speed, when
  there is one. The notes in `info.json` say what was changed from the defaults.
- Each gateway uses the endpoint that shows the real tools of the two origins. When a
  gateway has no such endpoint, the nearest equivalent is used and the note says so.
- The load generator makes one session for each worker and uses a new request id for each
  call, as a real client does.
- plugcode runs with its defaults: one worker thread and a token on the endpoint.

## Limits of this benchmark

- One machine, loopback only. A real network adds milliseconds to each call, for all
  gateways. Then the differences in latency are less important, and the differences in
  memory, size and start time stay.
- The origin is a mock that answers in about 45 µs. A real tool is slower.
- macOS only. Memory numbers on Linux are different.
- A call through a proxy has a floor: one more trip through the loopback network, about
  30 to 45 µs on this machine. No gateway can add less than that.
