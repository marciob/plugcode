"""Official Python SDK (`mcp`) client for the plugcode interop test.

Usage: py_client.py http <url> <token> <mode>      mode = legacy | auto | 2026-07-28
       py_client.py stdio <mode> <command> [args...]
Prints one JSON object on stdout.
"""

import asyncio
import json
import sys

import httpx2
from mcp import Client
from mcp.client.stdio import StdioServerParameters
from mcp.client.streamable_http import streamable_http_client


def dump(model):
    return model.model_dump(mode="json", by_alias=True, exclude_none=True)


async def main():
    out = {}
    if sys.argv[1] == "http":
        url, token, mode = sys.argv[2:5]
        http = httpx2.AsyncClient(headers={"Authorization": f"Bearer {token}"}, timeout=30)
        target = streamable_http_client(url, http_client=http)
    else:
        mode = sys.argv[2]
        target = StdioServerParameters(command=sys.argv[3], args=sys.argv[4:])
    progress = []

    async def on_progress(*args, **kwargs):
        progress.append([str(a) for a in args])

    async with Client(target, mode=mode, read_timeout_seconds=30) as c:
        out["protocol"] = c.protocol_version
        out["server"] = dump(c.server_info) if c.server_info else None
        tools = await c.list_tools()
        out["tools"] = [t.name for t in tools.tools]
        out["sum"] = dump(await c.call_tool("everything__get-sum", {"a": 2, "b": 40}))
        out["echo"] = dump(await c.call_tool("everything__echo", {"message": "py é \U0001F680"}))
        out["structured"] = dump(await c.call_tool("everything__get-structured-content", {"location": "Chicago"}))
        out["long"] = dump(
            await c.call_tool(
                "everything__trigger-long-running-operation",
                {"duration": 1, "steps": 3},
                progress_callback=on_progress,
            )
        )
        out["progress"] = len(progress)
        out["prompts"] = [p.name for p in (await c.list_prompts()).prompts]
        out["prompt"] = dump(await c.get_prompt("everything__args-prompt", {"city": "Paris", "state": "TX"}))
        out["resources"] = len((await c.list_resources()).resources)
        out["read"] = dump(await c.read_resource("demo://resource/dynamic/text/1"))
        try:
            await c.call_tool("everything__no-such-tool", {})
            out["unknown"] = "no error"
        except Exception as e:  # noqa: BLE001
            out["unknown"] = f"{type(e).__name__}: {e}"
    print(json.dumps(out))


asyncio.run(main())
