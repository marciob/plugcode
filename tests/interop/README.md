# plugcode interoperability test

Compares real MCP servers reached directly with the same servers reached through plugcode, with the official client SDKs.

1. Build the gateway: `cargo build --release` (in the repository root).
2. Install here, one time: `npm install`, then `uv venv .venv && uv pip install --python .venv/bin/python mcp mcp-server-time mcp-server-fetch`.
3. Optional, for the legacy-only 2025 Python servers: `uv venv .venv-old --python 3.12 && uv pip install --python .venv-old/bin/python mcp-server-time==2025.9.25 mcp-server-fetch==2025.4.7 mcp==1.19.0 'pydantic<2.12'`.
4. Run: `node run.mjs` (add `-v` to print the gateway log). It uses ports 19500, 19510 and 19511 and needs no network.
5. Each check prints one line: `PASS`, `FAIL` or `SKIP`, then the name. `INFO` lines give measurements (eras, timings, RSS). The exit code is 1 if a check fails.

All generated files are in `.run/` (configuration, temporary directories, `gateway.log`); the test deletes and makes it again on each run.
Clients: `@modelcontextprotocol/sdk` (legacy era), `@modelcontextprotocol/client` (2026-07-28 era), Python `mcp` through `py_client.py`, and the MCP Inspector CLI.
