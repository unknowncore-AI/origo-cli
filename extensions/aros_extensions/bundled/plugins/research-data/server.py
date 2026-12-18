#!/usr/bin/env python3
"""Stdio MCP tools for local research data; invocation ownership stays in the MCP runtime."""
import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import sys
from threading import Event

sys.dont_write_bytecode = True
from data import ResearchData


TOOLS = [
    {"name": "tables", "description": "List tables, views and their declared columns in a workspace SQLite database.",
     "inputSchema": {"type": "object", "properties": {
         "path": {"type": "string", "description": "Database path in the selected user workspace."}},
         "required": ["path"], "additionalProperties": False}},
    {"name": "query", "description": "Run a read-only SQLite query with bound parameters and a bounded result.",
     "inputSchema": {"type": "object", "properties": {
         "path": {"type": "string", "description": "Database path in the selected user workspace."},
         "sql": {"type": "string", "description": "Read-only SQL statement; bind values with parameters."},
         "parameters": {"type": ["array", "object", "null"],
                        "description": "Positional values for ? placeholders or named values for :name placeholders."},
         "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 200}},
         "required": ["path", "sql"], "additionalProperties": False}},
    {"name": "rows", "description": "Read a row and column page from a workspace CSV or TSV file, preserving quoted fields and cell text.",
     "inputSchema": {"type": "object", "properties": {
         "path": {"type": "string", "description": "Delimited file path in the selected user workspace."},
         "offset": {"type": "integer", "minimum": 0, "default": 0,
                    "description": "Data records to skip after the header, not physical lines."},
         "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 200},
         "column_offset": {"type": "integer", "minimum": 0, "default": 0},
         "column_limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 200},
         "delimiter": {"type": ["string", "null"], "minLength": 1, "maxLength": 1,
                       "description": "Single-character separator; omitted or null uses TAB for .tsv, comma otherwise."},
         "encoding": {"type": "string", "default": "utf-8-sig"}},
         "required": ["path"], "additionalProperties": False}},
]


def tool_result(result, *, is_error=False):
    structured = result if isinstance(result, dict) else {"result": result}
    if is_error:
        text = str(structured.get("error") or "Data read failed.")
    elif "tables" in structured:
        text = f"{len(structured['tables'])} table/view definitions."
    elif "rows" in structured:
        text = f"{len(structured['rows'])} rows, {len(structured['columns'])} columns."
    else:
        text = "Data read completed."
    if structured.get("truncated"):
        text += " Partial result."
    return {"content": [{"type": "text", "text": text}],
            "structuredContent": structured, "isError": is_error}


async def serve(workspace):
    data = ResearchData(workspace)
    methods = {"tables": data.tables, "query": data.query, "rows": data.rows}
    pending = {}

    def send(value):
        sys.stdout.buffer.write((json.dumps(value, ensure_ascii=False, allow_nan=False) + "\n").encode("utf-8"))
        sys.stdout.buffer.flush()

    def stop(request):
        task, cancel = request
        if cancel is not None:
            cancel.set()
        task.cancel()

    async def respond(message, cancel):
        request_id, method = message["id"], message.get("method")
        try:
            params = message.get("params", {})
            if not isinstance(params, dict):
                raise ValueError("params must be an object")
            if method == "initialize":
                value = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                         "serverInfo": {"name": "research-data", "version": "1.0.0"}}
            elif method == "ping":
                value = {}
            elif method == "tools/list":
                value = {"tools": TOOLS}
            elif method == "tools/call":
                name, arguments = params.get("name"), params.get("arguments", {})
                if not isinstance(name, str) or name not in methods:
                    raise ValueError("unknown tool")
                if not isinstance(arguments, dict):
                    raise ValueError("arguments must be an object")
                result = await asyncio.to_thread(methods[name], **arguments, cancel=cancel)
                value = tool_result(result)
            else:
                send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "method not supported"}})
                return
            send({"jsonrpc": "2.0", "id": request_id, "result": value})
        except Exception as error:
            if method == "tools/call":
                send({"jsonrpc": "2.0", "id": request_id,
                      "result": tool_result({"error": str(error)}, is_error=True)})
            else:
                send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32602, "message": str(error)}})
        finally:
            pending.pop(request_id, None)

    loop = asyncio.get_running_loop()
    input_executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="research-data-input")
    try:
        while line := await loop.run_in_executor(input_executor, sys.stdin.buffer.readline):
            try:
                message = json.loads(line)
                if not isinstance(message, dict):
                    raise ValueError("JSON-RPC message must be an object")
            except (ValueError, UnicodeError):
                send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "invalid JSON-RPC message"}})
                continue
            if "id" in message:
                request_id = message["id"]
                if isinstance(request_id, bool) or not isinstance(request_id, (str, int, float, type(None))):
                    send({"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "invalid request ID"}})
                elif request_id in pending:
                    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32600, "message": "duplicate active request ID"}})
                else:
                    cancel = Event() if message.get("method") == "tools/call" else None
                    pending[request_id] = (asyncio.create_task(respond(message, cancel)), cancel)
            elif message.get("method") == "notifications/cancelled":
                params = message.get("params", {})
                if isinstance(params, dict):
                    request_id = params.get("requestId")
                    if not isinstance(request_id, bool) and isinstance(request_id, (str, int, float)) and request_id in pending:
                        stop(pending[request_id])
    finally:
        requests = list(pending.values())
        for request in requests:
            stop(request)
        await asyncio.gather(*(task for task, _ in requests), return_exceptions=True)
        input_executor.shutdown(wait=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--workspace", type=Path, required=True)
    args = parser.parse_args()
    asyncio.run(serve(args.workspace.resolve(strict=True)))
