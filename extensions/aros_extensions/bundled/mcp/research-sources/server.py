#!/usr/bin/env python3
"""Stdio MCP endpoint; invocation persistence and cancellation belong to the host."""
import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
from functools import partial
import json
from pathlib import Path
import sys
import threading

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).parent))
from sources import Sources, SourceError

LIMIT = {"type": "integer", "minimum": 1, "maximum": 20, "default": 5}
ABSTRACT = {"type": "boolean", "default": False, "description": "Include the source's available abstract in each record."}
TOOLS = [
    {"name": "crossref_search", "description": "Search Crossref scholarly works by bibliographic text. Returns compact source records; pass next as arguments for the following page. Use returned URLs with Knowledge to acquire full text.",
     "inputSchema": {"type": "object", "properties": {"query": {"type": "string", "minLength": 1},
                     "limit": LIMIT, "cursor": {"type": "string", "default": "*"}, "include_abstract": ABSTRACT},
                     "required": ["query"], "additionalProperties": False}},
    {"name": "crossref_doi", "description": "Retrieve the registered Crossref metadata for one DOI or doi.org URL; missing metadata stays absent. This does not fetch the article's full text.",
     "inputSchema": {"type": "object", "properties": {"doi": {"type": "string", "minLength": 1},
                     "include_abstract": ABSTRACT}, "required": ["doi"], "additionalProperties": False}},
    {"name": "arxiv_search", "description": "Search arXiv preprints using API syntax, e.g. ti:transformer AND cat:cs.CL or id:1706.03762. Returns versioned identifiers and source links. Pass next for another page; this server spaces arXiv requests by three seconds.",
     "inputSchema": {"type": "object", "properties": {"query": {"type": "string", "minLength": 1},
                     "limit": LIMIT, "start": {"type": "integer", "minimum": 0, "default": 0},
                     "sort_by": {"type": "string", "enum": ["relevance", "lastUpdatedDate", "submittedDate"], "default": "relevance"},
                     "include_abstract": ABSTRACT}, "required": ["query"], "additionalProperties": False}},
]


async def serve(workspace=None, *, connection_file=None):
    loop = asyncio.get_running_loop()
    sources = Sources(workspace, connection_file=connection_file)
    pending = {}
    actions = {tool["name"]: getattr(sources, tool["name"]) for tool in TOOLS}

    def send(value):
        sys.stdout.buffer.write((json.dumps(value, ensure_ascii=False) + "\n").encode("utf-8"))
        sys.stdout.buffer.flush()

    async def respond(message):
        request_id = message["id"]
        method = message.get("method")
        params = message.get("params", {})
        cancelled = threading.Event()
        try:
            if not isinstance(params, dict):
                raise ValueError("params must be an object")
            if method == "initialize":
                value = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                         "serverInfo": {"name": "research-sources", "version": "1.0.1"}}
            elif method == "ping":
                value = {}
            elif method == "tools/list":
                value = {"tools": TOOLS}
            elif method == "tools/call":
                name, arguments = params.get("name"), params.get("arguments", {})
                if name not in actions or not isinstance(arguments, dict):
                    raise ValueError("unknown tool or invalid arguments")
                if name == "arxiv_search":
                    request = partial(actions[name], **arguments, cancelled=cancelled)
                    result = await loop.run_in_executor(arxiv, request)
                else:
                    result = await asyncio.to_thread(actions[name], **arguments, cancelled=cancelled)
                summary = f"Retrieved {len(result['items'])} {result['source']} record(s)."
                value = {"content": [{"type": "text", "text": summary}],
                         "structuredContent": result, "isError": False}
            else:
                send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "method not supported"}})
                return
            send({"jsonrpc": "2.0", "id": request_id, "result": value})
        except Exception as error:
            expected = isinstance(error, (ValueError, TypeError, KeyError, OSError, SourceError))
            if method == "tools/call":
                details = error.error if isinstance(error, SourceError) else {
                    "code": "invalid_request_or_response" if expected else "internal_error", "message": str(error)}
                result = {"error": details}
                send({"jsonrpc": "2.0", "id": request_id, "result": {"isError": True,
                      "content": [{"type": "text", "text": f"Research source request failed ({details['code']})."}], "structuredContent": result}})
            else:
                send({"jsonrpc": "2.0", "id": request_id,
                      "error": {"code": -32602 if expected else -32603, "message": str(error)}})
        finally:
            cancelled.set()
            pending.pop(request_id, None)

    reader = ThreadPoolExecutor(max_workers=1, thread_name_prefix="mcp-stdin")
    arxiv = ThreadPoolExecutor(max_workers=1, thread_name_prefix="mcp-arxiv")
    try:
        while line := await loop.run_in_executor(reader, sys.stdin.buffer.readline):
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
        arxiv.shutdown(wait=False, cancel_futures=True)
        reader.shutdown(wait=False, cancel_futures=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    location = parser.add_mutually_exclusive_group(required=True)
    location.add_argument("--workspace", type=Path)
    location.add_argument("--config", type=Path, help="Use a standalone connection JSON file")
    args = parser.parse_args()
    asyncio.run(serve(args.workspace.resolve(strict=True) if args.workspace else None,
                      connection_file=args.config.resolve() if args.config else None))
