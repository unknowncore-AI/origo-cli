#!/usr/bin/env python3
"""Stateless stdio MCP formatter; file delivery remains with the calling Agent."""
import json
import sys

sys.dont_write_bytecode = True
from library import render

TOOL = {
    "name": "library_render",
    "description": "Format supplied research-source records as a Markdown table, BibTeX or interactive HTML. Returns one complete file's content for the caller to save with its existing file tool; does not write files or fetch sources.",
    "inputSchema": {
        "type": "object",
        "properties": {
            "records": {"type": "array", "items": {"type": "object", "required": ["title"], "properties": {
                "title": {"type": "string", "minLength": 1},
                "authors": {"type": "array", "items": {"anyOf": [
                    {"type": "string"}, {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}}]}},
                "published": {"type": "string"}, "doi": {"type": "string"}, "arxiv_id": {"type": "string"},
                "url": {"type": "string"}, "source": {"type": "string"}, "id": {"type": "string"},
                "abstract": {"type": "string"}, "container_title": {"type": "string"}
            }}},
            "format": {"type": "string", "enum": ["markdown", "bibtex", "html"]},
            "title": {"type": "string", "default": "Research library"}
        },
        "required": ["records", "format"], "additionalProperties": False
    },
    "outputSchema": {"type": "object", "properties": {
        "format": {"type": "string"}, "media_type": {"type": "string"}, "filename": {"type": "string"},
        "record_count": {"type": "integer"}, "content": {"type": "string"}
    }, "required": ["format", "media_type", "filename", "record_count", "content"], "additionalProperties": False},
    "annotations": {"readOnlyHint": True, "idempotentHint": True, "openWorldHint": False}
}


def respond(message):
    method, params = message.get("method"), message.get("params", {})
    if method == "initialize":
        return {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                "serverInfo": {"name": "research-library", "version": "1.0.1"}}
    if method == "ping":
        return {}
    if method == "tools/list":
        return {"tools": [TOOL]}
    if method == "tools/call":
        try:
            if not isinstance(params, dict):
                raise ValueError("params must be an object")
            if params.get("name") != TOOL["name"]:
                raise ValueError("unknown tool")
            result = render(**params.get("arguments", {}))
            return {"content": [{"type": "text", "text": f"Prepared {result['filename']} from {result['record_count']} source records. Save structuredContent.content with the existing file tool."}],
                    "structuredContent": result, "isError": False}
        except Exception as error:
            return {"content": [{"type": "text", "text": str(error)}], "isError": True}
    raise LookupError("method not supported")


def main():
    for line in sys.stdin.buffer:
        message = None
        try:
            message = json.loads(line)
            if "id" not in message:
                continue
            response = {"jsonrpc": "2.0", "id": message["id"], "result": respond(message)}
        except LookupError as error:
            response = {"jsonrpc": "2.0", "id": message.get("id"), "error": {"code": -32601, "message": str(error)}}
        except (ValueError, TypeError) as error:
            response = {"jsonrpc": "2.0", "id": message.get("id") if isinstance(message, dict) else None,
                        "error": {"code": -32700, "message": str(error)}}
        sys.stdout.buffer.write(json.dumps(response, ensure_ascii=False).encode("utf-8") + b"\n")
        sys.stdout.buffer.flush()


if __name__ == "__main__":
    main()
