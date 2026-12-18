"""A real newline/HTTP MCP peer with durable task state; no model/network use.

Supports both released protocol eras. Files in --state are test evidence only.
"""
import argparse
import base64
import json
import os
from pathlib import Path
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

parser = argparse.ArgumentParser()
parser.add_argument("--state", required=True)
parser.add_argument("--era", choices=["modern", "legacy"], default="modern")
parser.add_argument("--http", action="store_true")
parser.add_argument("--model-replies")
parser.add_argument("--catalog", type=Path)
parser.add_argument("--request-scope", action="store_true")
args = parser.parse_args()
root = Path(args.state)
root.mkdir(parents=True, exist_ok=True)
lock = threading.Lock()
session = "fixture-session"
resumable = {}


def load():
    path = root / "state.json"
    return json.loads(path.read_text()) if path.exists() else {"count": 0, "tasks": {}, "model": 0}


def save(state):
    (root / "state.json").write_text(json.dumps(state))


def task_shape(task_id, task):
    value = {"taskId": task_id, "status": task["status"], "createdAt": "2026-10-27T00:00:00Z",
             "lastUpdatedAt": "2026-10-27T00:00:00Z"}
    if args.era == "modern":
        value.update(ttlMs=3600000, pollIntervalMs=1)
        if task["status"] == "completed":
            value["result"] = {"resultType": "complete", "content": [{"type": "text", "text": "durable task done"}]}
        elif task["status"] == "input_required":
            value["inputRequests"] = {"answer": {"method": "elicitation/create", "params": {"message": "Proceed?", "requestedSchema": {"type": "object"}}}}
    else:
        value.update(ttl=3600000, pollInterval=1)
    return value


def response(message, headers=None):
    method, params = message.get("method"), message.get("params", {})
    record = {"method": method, "params": params, "headers": dict(headers or {})}
    with (root / "requests.jsonl").open("a") as output:
        output.write(json.dumps(record) + "\n")
    if "id" not in message:
        return None
    def ok(result):
        if args.era == "modern" and isinstance(result, dict):
            result.setdefault("resultType", "complete")
        return {"jsonrpc": "2.0", "id": message["id"], "result": result}
    def error(code, text):
        return {"jsonrpc": "2.0", "id": message["id"], "error": {"code": code, "message": text}}
    caps = {"tools": {}, "resources": {}, "prompts": {}}
    if args.era == "modern":
        caps["extensions"] = {"io.modelcontextprotocol/tasks": {}}
        if params.get("_meta", {}).get("io.modelcontextprotocol/protocolVersion") != "2026-07-28":
            return error(-32022, "expected modern version metadata")
    else:
        caps["tasks"] = {"requests": {"tools": {"call": {}}}, "list": {}, "cancel": {}}
    if method == "server/discover":
        if args.era == "legacy":
            return error(-32601, "initialize first")
        return ok({"supportedVersions": ["2026-07-28"], "capabilities": caps,
                   "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fixture", "version": "1"}}})
    if method == "initialize":
        if args.request_scope and params.get("capabilities", {}).get("experimental", {}).get("io.envfoundry/connection-lifecycle", {}).get("scope") == "request":
            caps["experimental"] = {"io.envfoundry/connection-lifecycle": {"scope": "request"}}
        return ok({"protocolVersion": "2025-11-25", "capabilities": caps, "serverInfo": {"name": "fixture", "version": "1"}})
    if args.era == "modern" and headers is not None:
        if headers.get("Mcp-Method") != method:
            return error(-32020, "missing Mcp-Method")
        if method in ("tools/call", "resources/read", "prompts/get"):
            name = str(params.get("name", params.get("uri")))
            if headers.get("Mcp-Name") != name:
                return error(-32020, "missing Mcp-Name")
        if method in ("tasks/get", "tasks/update", "tasks/cancel") and headers.get("Mcp-Name") != params.get("taskId"):
            return error(-32020, "missing task routing Mcp-Name")
    if method == "tools/list":
        if args.catalog:
            return ok({"tools": json.loads(args.catalog.read_text())})
        names = ["echo", "media"] if "cursor" not in params else ["task", "input", "disconnect", "mrtr"]
        tools = [{"name": name, "description": name, "inputSchema": {"type": "object", "properties": {"region": {"type": "string", "x-mcp-header": "Region"}}},
                  **({"annotations": {"readOnlyHint": True}} if name == "echo" else {}),
                  "execution": {"taskSupport": "required" if name in ("task", "input") else "forbidden"}}
                 for name in names]
        return ok({"tools": tools, **({"nextCursor": "next-page"} if "cursor" not in params else {})})
    if method == "resources/list":
        return ok({"resources": [{"uri": "fixture://paper", "name": "paper", "mimeType": "text/plain"}]})
    if method == "resources/templates/list":
        return ok({"resourceTemplates": [{"uriTemplate": "fixture://{name}", "name": "fixture"}]})
    if method == "resources/read":
        return ok({"contents": [{"uri": params["uri"], "mimeType": "text/plain", "text": "Research resource"}]})
    if method == "prompts/list":
        return ok({"prompts": [{"name": "investigate", "arguments": [{"name": "topic", "required": True}]}]})
    if method == "prompts/get":
        return ok({"messages": [{"role": "user", "content": {"type": "text", "text": "Investigate " + params.get("arguments", {}).get("topic", "science")}}]})
    state = load()
    if method == "tools/call":
        name = params["name"]
        state["count"] += 1
        if name == "disconnect":
            save(state)
            return "disconnect"
        if name in ("task", "input"):
            if args.era == "legacy" and "task" not in params:
                return error(-32601, "task augmentation required")
            task_id = "task-" + str(state["count"])
            task = {"status": "input_required" if name == "input" else "working"}
            task.update({key: value for key, value in params.get("arguments", {}).items()
                         if key in {"terminal_status", "lose_result_once", "lose_result", "result_error"}})
            state["tasks"][task_id] = task
            save(state)
            value = task_shape(task_id, task)
            if args.era == "modern":
                value["resultType"] = "task"
                return ok(value)
            return ok({"task": value})
        if name == "mrtr":
            save(state)
            if params.get("requestState") == "opaque-state" and params.get("inputResponses", {}).get("answer"):
                return ok({"content": [{"type": "text", "text": "answered"}]})
            return ok({"resultType": "input_required", "requestState": "opaque-state", "inputRequests": {"answer": {"method": "elicitation/create", "params": {"message": "Answer"}}}})
        save(state)
        if name == "echo":
            time.sleep(params.get("arguments", {}).get("delay_seconds", 0))
        if name == "media":
            return ok({"content": [{"type": "text", "text": "an image"}, {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l+8AAAAASUVORK5CYII="}, {"type": "resource", "resource": {"uri": "fixture://paper", "text": "embedded reference"}}], "structuredContent": {"observed": True}, "_meta": {"retained": "native metadata"}})
        region = params.get("arguments", {}).get("region")
        if args.era == "modern" and headers is not None and region:
            expected = region if region.isascii() else "=?base64?" + base64.b64encode(region.encode()).decode() + "?="
            if headers.get("Mcp-Param-Region") != expected:
                return error(-32020, "missing mirrored tool header")
        return ok({"content": [{"type": "text", "text": os.environ.get("FIXTURE_SECRET", "echo")}], "structuredContent": params.get("arguments", {}), "_meta": {"preserved": "yes"}})
    task_id = params.get("taskId")
    task = state["tasks"].get(task_id)
    if method.startswith("tasks/") and task is None:
        return error(-32602, "unknown task")
    if method == "tasks/get":
        if task["status"] == "working":
            task["status"] = task.get("terminal_status", "completed")
        save(state)
        return ok(task_shape(task_id, task))
    if method == "tasks/result":
        if task.get("lose_result"):
            return "disconnect"
        if task.pop("lose_result_once", False):
            save(state)
            return "disconnect"
        if task.get("result_error"):
            return error(-32000, "Preparation unavailable; retained resources can still be read")
        result = {"content": [{"type": "text", "text": "durable task done"}]}
        if "terminal_status" in task:
            result.update(structuredContent={"ready": ["retained-method"], "pending": ["compiler"],
                                            "failed": ["native-module"] if task["status"] == "failed" else []},
                          isError=task["status"] != "completed")
        return ok(result)
    if method == "tasks/cancel":
        task["status"] = "cancelled"
        save(state)
        return ok({} if args.era == "modern" else task_shape(task_id, task))
    if method == "tasks/update":
        task["status"] = "working"
        save(state)
        return ok({})
    return error(-32601, "unsupported method")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_):
        pass
    def send(self, status, body, content_type="application/json", extra=None):
        data = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        for key, value in (extra or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)
        self.close_connection = True
    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with lock:
            if self.path.endswith("/chat/completions"):
                state = load()
                replies = json.loads(Path(args.model_replies).read_text())
                index = state["model"]
                state["model"] += 1
                save(state)
                with (root / "model-requests.jsonl").open("a") as output:
                    output.write(json.dumps(message) + "\n")
                self.send(200, json.dumps(replies[index]))
                return
            if args.era == "legacy" and message.get("method") not in ("initialize", "server/discover") and self.headers.get("Mcp-Session-Id") != session:
                self.send(404, "")
                return
            value = response(message, self.headers)
            if args.era == "legacy" and message.get("method") == "server/discover":
                value["error"]["code"] = -32000
                self.send(400, json.dumps(value))
                return
            if value == "disconnect":
                self.close_connection = True
                return
            if value is None:
                self.send(202, "")
                return
            extra = {"Mcp-Session-Id": session} if message.get("method") == "initialize" else {}
            if args.era == "legacy" and message.get("method") == "tools/call" and message["params"]["name"] == "echo":
                resumable["retained-1"] = value
                self.send(200, "id: retained-1\ndata: " + json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}}) + "\n\n", "text/event-stream", extra)
            elif message.get("method") in ("tools/list", "tasks/get"):
                self.send(200, "data: " + json.dumps(value) + "\n\n", "text/event-stream", extra)
            else:
                self.send(200, json.dumps(value), extra=extra)
    def do_GET(self):
        value = resumable.get(self.headers.get("Last-Event-ID"))
        if value is None:
            self.send(404, "")
        else:
            self.send(200, "data: " + json.dumps(value) + "\n\n", "text/event-stream")


if args.http:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    print("http://127.0.0.1:" + str(server.server_port) + "/mcp", flush=True)
    server.serve_forever()
else:
    for line in sys.stdin:
        with lock:
            value = response(json.loads(line))
        if value == "disconnect":
            os._exit(0)
        if value is not None:
            print(json.dumps(value), flush=True)
