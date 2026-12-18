#!/usr/bin/env python3
"""Stdio MCP adapter for a locally installed Wolfram engine."""
import argparse
import asyncio
import json
from pathlib import Path
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).parent / "scripts"))
from wolfram import run_file, status


TOOLS = [
    {"name": "wolfram_status", "description": "Discover a local Wolfram executable; this does not certify activation or a computation.",
     "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False}},
    {"name": "wolfram_run_file", "description": "Run a workspace .wl file locally and retain bounded previews and complete output files.",
     "inputSchema": {"type": "object", "properties": {"script": {"type": "string"},
                     "output_directory": {"type": "string", "default": "wolfram-evidence"},
                     "timeout_sec": {"type": "integer", "minimum": 1, "maximum": 600, "default": 120}},
                     "required": ["script"], "additionalProperties": False}},
]


async def serve(workspace):
    pending = {}

    def send(value):
        print(json.dumps(value, ensure_ascii=False), flush=True)

    async def respond(message):
        request_id = message["id"]
        method = message.get("method")
        params = message.get("params", {})
        try:
            if method == "initialize":
                value = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                         "serverInfo": {"name": "wolfram-local", "version": "1.0.0"}}
            elif method == "ping":
                value = {}
            elif method == "tools/list":
                value = {"tools": TOOLS}
            elif method == "tools/call":
                name, arguments = params.get("name"), params.get("arguments", {})
                if name == "wolfram_status" and not arguments:
                    result = status()
                    failed = False
                elif name == "wolfram_run_file":
                    result = await run_file(workspace, **arguments)
                    failed = result["status"] != "succeeded"
                else:
                    raise ValueError("unknown tool or invalid arguments")
                value = {"content": [{"type": "text", "text": json.dumps(result, ensure_ascii=False)}], "isError": failed}
            else:
                send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "method not supported"}})
                return
            send({"jsonrpc": "2.0", "id": request_id, "result": value})
        except (ValueError, TypeError, OSError) as error:
            if method == "tools/call":
                send({"jsonrpc": "2.0", "id": request_id, "result": {"isError": True,
                      "content": [{"type": "text", "text": str(error)}]}})
            else:
                send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32602, "message": str(error)}})
        finally:
            pending.pop(request_id, None)

    try:
        while line := await asyncio.to_thread(sys.stdin.buffer.readline):
            try:
                message = json.loads(line)
                if not isinstance(message, dict):
                    raise ValueError("JSON-RPC message must be an object")
            except (ValueError, UnicodeError):
                send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "invalid JSON-RPC message"}})
                continue
            if "id" in message:
                if message["id"] in pending:
                    send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32600, "message": "duplicate active request ID"}})
                else:
                    pending[message["id"]] = asyncio.create_task(respond(message))
            elif message.get("method") == "notifications/cancelled":
                task = pending.get(message.get("params", {}).get("requestId"))
                if task:
                    task.cancel()
    finally:
        tasks = list(pending.values())
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--workspace", type=Path, required=True)
    args = parser.parse_args()
    asyncio.run(serve(args.workspace.resolve(strict=True)))
