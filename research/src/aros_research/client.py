"""HTTP control and durable event reads from the shared Rust host."""
from __future__ import annotations

import base64
from email.message import Message as HeaderMessage
import json
import os
from ipaddress import ip_address
from typing import TYPE_CHECKING, Any, BinaryIO, Iterator
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlencode, urlsplit
from urllib.request import ProxyHandler, Request, build_opener
from urllib.response import addinfourl

if TYPE_CHECKING:
    from aros_protocol import (
        EmbeddingRequest, EmbeddingResponse, HostCapabilities, Message, RunControlState,
        RunDomainControlState, RunDomainInterruption, RunDomainInterruptionRequest,
        RunEvent, RunSnapshot, RunSpec, Scope, ToolResult,
    )


class HarnessError(RuntimeError):
    def __init__(self, status: int, error: dict[str, Any]):
        self.status = status
        self.error = error
        super().__init__(error.get("message", f"Harness returned HTTP {status}"))


class NetworkError(URLError):
    def __init__(self, error):
        self.code = error["code"]
        super().__init__(error["message"])


class _HarnessProxyHandler(ProxyHandler):
    def proxy_open(self, request, proxy, scheme):
        # Local control traffic stays on this machine even without NO_PROXY.
        host = urlsplit(request.full_url).hostname or ""
        if host.rstrip(".") == "localhost":
            return None
        try:
            if ip_address(host).is_loopback:
                return None
        except ValueError:
            pass
        return super().proxy_open(request, proxy, scheme)


def sse_events(stream: BinaryIO) -> Iterator[dict[str, Any]]:
    data: list[str] = []
    kind = "message"
    for raw in stream:
        line = raw.decode("utf-8").rstrip("\r\n")
        if not line:
            if data:
                payload = json.loads("\n".join(data))
                if kind == "stream_error":
                    details = payload.get("details")
                    status = details.get("http_status") if isinstance(details, dict) else None
                    if type(status) is not int or not 400 <= status < 600:
                        status = 500
                    raise HarnessError(status, payload)
                yield payload
            data = []
            kind = "message"
        elif not line.startswith(":"):
            field, _, value = line.partition(":")
            value = value[1:] if value.startswith(" ") else value
            if field == "data":
                data.append(value)
            elif field == "event":
                kind = value
    # An unfinished frame is not a committed event; reconnect from the last
    # complete event rather than advancing a cursor past incomplete delivery.


class HttpHarnessClient:
    def __init__(self, base_url: str = "http://127.0.0.1:8780", timeout: float = 30, *, bearer_token: str | None = None):
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout
        self._bearer_token = os.environ.get("AROS_HARNESS_TOKEN") if bearer_token is None else bearer_token
        self._job_result_inbox = None
        self._research_binding_source = None
        self._opener = build_opener(_HarnessProxyHandler())

    def _open(self, path: str, payload: dict[str, Any] | list[dict[str, Any]] | bytes | None = None, *, stream: bool = False, method=None, timeout=None):
        data = payload if isinstance(payload, bytes) else (
            None if payload is None else json.dumps(payload, ensure_ascii=False).encode("utf-8"))
        headers = {"Accept": "text/event-stream" if stream else "application/json"}
        if self._bearer_token:
            headers["Authorization"] = "Bearer " + self._bearer_token
        if data is not None:
            headers["Content-Type"] = "application/octet-stream" if isinstance(payload, bytes) else "application/json"
        request = Request(self.base_url + path, data=data, headers=headers, method=method)
        try:
            return self._opener.open(request, timeout=self.timeout if timeout is None else timeout)
        except HTTPError as exc:
            with exc:
                body = exc.read()
            try:
                error = json.loads(body)
            except (ValueError, UnicodeDecodeError):
                error = {"code": "http_error", "message": f"Harness returned HTTP {exc.code}"}
            raise HarnessError(exc.code, error) from exc

    def open_http(self, request, *, timeout):
        payload = {"url": request.full_url, "method": request.get_method(),
                   "headers": dict(request.header_items()), "timeout_seconds": timeout}
        if request.data is not None:
            payload["body_base64"] = base64.b64encode(request.data).decode("ascii")
        try:
            stream = self._open("/v1/network/requests", payload, timeout=timeout + 1)
        except HarnessError as error:
            raise NetworkError(error.error) from error
        headers = HeaderMessage()
        for key, value in stream.headers.items():
            if key.lower().startswith("x-aros-http-"):
                headers[key[len("x-aros-http-"):]] = value
        try:
            status = int(stream.headers["x-aros-status-code"])
        except (ValueError, TypeError):
            stream.close()
            raise NetworkError({"code": "network_protocol", "message": "Host returned an invalid HTTP response"}) from None
        response = addinfourl(stream, headers, request.full_url, status)
        if status >= 300:
            raise HTTPError(request.full_url, status, "Source returned HTTP " + str(status), headers, response)
        return response

    def send_smtp(self, request):
        with self._open("/v1/network/smtp", request, timeout=35) as response:
            return json.load(response)

    def _json(self, path: str, payload: dict[str, Any] | list[dict[str, Any]] | bytes | None = None, *, method=None):
        from .loop_compat import metadata
        with self._open(path, payload, method=method) as response:
            return metadata(json.load(response))

    @staticmethod
    def _run_path(run_id: str) -> str:
        return "/v1/runs/" + quote(run_id, safe="")

    def capabilities(self) -> HostCapabilities:
        capabilities = self._json("/v1/capabilities")
        self._job_result_inbox = capabilities.get("job_result_inbox", False)
        return capabilities

    def ensure_directory(self, path):
        return self._json("/v1/files/directory", {"path": path})

    def read_text(self, path):
        with self.open_file(path) as response:
            return response.read().decode("utf-8")

    def open_file(self, path):
        return self._open("/v1/files/content?" + urlencode({"path": path}))

    def file_stat(self, path):
        return self._json("/v1/files/stat?" + urlencode({"path": path}))

    def capture_directory(self, path, *, snapshot_id=None, max_bytes=None, max_entries=None, timeout=None):
        query = {"path": path}
        query.update({name: value for name, value in {
            "snapshot_id": snapshot_id, "max_bytes": max_bytes, "max_entries": max_entries, "timeout": timeout,
        }.items() if value is not None})
        return self._open("/v1/files/capture?" + urlencode(query))

    def observe_files(self, paths):
        return self._json("/v1/files/observations", {"paths": list(paths)})

    def resolve_file_path(self, path):
        return self._json("/v1/files/resolve?" + urlencode({"path": path}))["path"]

    def file_page(self, path, *, cursor=None, max_entries=128):
        query = {"path": path, "max_entries": max_entries}
        if cursor is not None:
            query["cursor"] = cursor
        return self._json("/v1/files/page?" + urlencode(query))

    def write_text(self, path, text, *, expected_sha256=None):
        query = {"path": path}
        if expected_sha256 is not None:
            query["expected_sha256"] = expected_sha256
        return self._json("/v1/files/content?" + urlencode(query), text.encode("utf-8"), method="PUT")

    def move_file(self, source, destination, *, command_id=None):
        payload = {"source": source, "destination": destination}
        if command_id is not None:
            payload["command_id"] = command_id
        return self._json("/v1/files/move", payload)

    def delete_file(self, path, *, command_id, expected_sha256=None):
        payload = {"path": path, "command_id": command_id, "recursive": False}
        if expected_sha256 is not None:
            payload["expected_sha256"] = expected_sha256
        return self._json("/v1/files/delete", payload)

    def extension_runtime(self):
        return self._json("/v1/mcp/packages")

    def model_connections(self):
        return self._json("/v1/models")

    def stored_credential(self, reference):
        if not isinstance(reference, str) or not reference.startswith("secret:") or not reference[7:]:
            raise ValueError("Select a saved service credential")
        return self._json("/v1/credentials/" + quote(reference[7:], safe="") + "/value")["api_key"]

    def embeddings(self, request: EmbeddingRequest) -> EmbeddingResponse:
        return self._json("/v1/embeddings", request)

    def model_catalog(self, model):
        return self._json("/v1/models/catalog", model)

    def model_metadata(self, model, model_ids):
        return self._json("/v1/models/metadata", {"provider": model["provider"],
            "base_url": model.get("base_url", ""), "model_ids": list(model_ids)})

    def control_extension(self, action, *, kind, name, revision, command_id=None):
        if action not in {"activate", "disable", "unregister"}:
            raise ValueError("Unknown extension execution operation")
        return self._json("/v1/mcp/packages/" + action,
                          {"kind": kind, "name": name, "revision": revision,
                           **({"command_id": command_id} if command_id is not None else {})})

    def snapshot_workspace(self, relative_path, command_id):
        return self._workspace_snapshot("/v1/workspace/snapshots",
                                        {"relative_path": relative_path, "command_id": command_id})

    def _workspace_snapshot(self, path, payload):
        from .loop_compat import metadata
        with self._open(path, payload, stream=True) as response:
            if not response.headers.get("Content-Type", "").startswith("text/event-stream"):
                return metadata(json.load(response))
            for reference in sse_events(response):
                return metadata(reference)
        raise HarnessError(502, {"code": "snapshot_interrupted", "retryable": True,
                                "message": "Workspace snapshot connection ended before its saved receipt arrived"})

    def preview_purge_runs(self, scope, run_ids, session_id=None):
        payload = {"scope": scope, "run_ids": run_ids}
        if session_id is not None:
            payload["session_id"] = session_id
        return self._json("/v1/runs/purge/preview", payload)

    def purge_runs(self, scope, run_ids, command_id, session_id=None):
        payload = {"scope": scope, "run_ids": run_ids, "command_id": command_id}
        if session_id is not None:
            payload["session_id"] = session_id
        return self._json("/v1/runs/purge", payload)

    def purge_session_assets(self, session_id, roots, snapshots, command_id):
        return self._json("/v1/workspace/session-assets/purge", {
            "command_id": command_id, "session_id": session_id, "roots": roots, "snapshots": snapshots})

    def restore_workspace(self, snapshot_id, target_workspace, command_id):
        return self._workspace_snapshot("/v1/workspace/snapshots/" + quote(snapshot_id, safe="") + "/restore",
                                        {"snapshot_id": snapshot_id, "target_root": target_workspace, "command_id": command_id})

    def create(self, spec: RunSpec, command_id: str, *, initial_job_deliveries=(),
               initial_context_refresh=False) -> RunSnapshot:
        request = {"command_id": command_id, "spec": spec}
        if initial_job_deliveries:
            request["initial_job_deliveries"] = list(initial_job_deliveries)
        if initial_context_refresh:
            request["initial_context_refresh"] = True
        snapshot = self._json("/v1/runs", request)
        if self._research_binding_source is not None and spec.get("domain", {}).get("kind") == "standalone":
            self._research_binding_source.register_created(spec["run_id"])
        return snapshot

    def set_research_binding_source(self, source):
        self._research_binding_source = source

    def register_research_bindings(self, bindings):
        return self._json("/v1/runs/research-bindings", {"bindings": list(bindings)})

    def import_run(self, request: dict) -> RunSnapshot:
        return self._json("/v1/runs/import", request)

    def job_inbox(self, session_id, *, after=0, limit=100):
        if self._job_result_inbox is None:
            self.capabilities()
        if not self._job_result_inbox:
            return {"items": [], "has_more": False, "next_after": after}
        return self._json("/v1/jobs/inbox?" + urlencode({"session_id": session_id, "after": after, "limit": limit}))

    def deliver_job_result(self, delivery_id, target_run_id, command_id):
        return self._json("/v1/jobs/" + quote(delivery_id, safe="") + "/deliver",
                          {"command_id": command_id, "target_run_id": target_run_id})

    def jobs(self, scope, session_id, *, loop_id=None, domain_id=None, outstanding_only=False, after=None, limit=100):
        query = {**scope, "session_id": session_id, "limit": limit,
                 "outstanding_only": str(outstanding_only).lower()}
        if after is not None:
            query["after"] = after
        if loop_id is not None:
            query["loop_id"] = loop_id
        if domain_id is not None:
            query["domain_id"] = domain_id
        return self._json("/v1/jobs?" + urlencode(query))

    def control_jobs(self, scope, session_id, action, command_id, *, loop_id=None):
        payload = {"scope": scope, "session_id": session_id, "action": action, "command_id": command_id}
        if loop_id is not None:
            payload["loop_id"] = loop_id
        return self._json("/v1/jobs/control", payload)

    def get(self, run_id: str) -> RunSnapshot:
        return self._json(self._run_path(run_id))

    def state(self, run_id: str) -> RunControlState:
        return self._json(self._run_path(run_id) + "/state")

    def context_archive(self, run_id: str, version: int):
        return self._json(self._run_path(run_id) + f"/context/{version}")

    def update_context(self, run_id, messages, source_ref, command_id, *, expected_revision,
                       initial_context_refresh=False):
        request = {
            "command_id": command_id, "messages": messages, "source_ref": source_ref,
            "expected_revision": expected_revision}
        if initial_context_refresh:
            request["initial_context_refresh"] = True
        return self._json(self._run_path(run_id) + "/context", request)

    def usage(self, run_id):
        return self._json(self._run_path(run_id) + "/usage")

    def usage_batch(self, run_ids):
        return self._json("/v1/runs/usage", {"run_ids": list(run_ids)})

    def work_batch(self, run_ids):
        return self._json("/v1/runs/work", {"run_ids": list(run_ids)})

    def list_executions(self, run_id, *, after=None, limit=100):
        query = {"run_id": run_id, "limit": limit}
        if after is not None:
            query["after"] = after
        return self._json("/v1/executions?" + urlencode(query))

    def execution(self, execution_id):
        return self._json("/v1/executions/" + quote(execution_id, safe=""))

    def start_execution(self, request):
        return self._json("/v1/executions", request)

    def prepare_extension_source(self, run_id, tool_call_id):
        return self._json("/v1/extensions/source-executions", {
            "run_id": run_id, "tool_call_id": tool_call_id})

    def prepare_user_extension_source(self, arguments, *, command_id=None):
        return self._json("/v1/extensions/source-executions", {
            "arguments": arguments, "command_id": command_id})

    def start_knowledge_parse(self, request):
        return self._json("/v1/knowledge/parse", request)

    def seedenv_preparation(self, request):
        return self._json("/v1/seedenv/executions", request)

    def seedenv_result(self, execution_id=None):
        query = "?" + urlencode({"execution_id": execution_id}) if execution_id else ""
        return self._json("/v1/seedenv/executions" + query)

    def execution_output(self, execution_id, *, stream="stdout", offset=0, max_bytes=65536):
        query = urlencode({"stream": stream, "offset": offset, "max_bytes": max_bytes})
        return self._json("/v1/executions/" + quote(execution_id, safe="") + "/output?" + query)

    def budget_group(self, group_id, *, reference_prices=False):
        query = "?reference_prices=true" if reference_prices else ""
        return self._json("/v1/budgets/" + quote(group_id, safe="") + query)

    def update_budget_group(self, group_id, scope, max_total_tokens, command_id, *, expected_revision=None, session_id=None):
        payload = {"command_id": command_id, "scope": scope, "max_total_tokens": max_total_tokens}
        if expected_revision is not None:
            payload["expected_revision"] = expected_revision
        if session_id is not None:
            payload["session_id"] = session_id
        return self._json("/v1/budgets/" + quote(group_id, safe=""), payload)

    def bind_budget_group(self, group_id, run_ids, command_id):
        return self._json("/v1/budgets/" + quote(group_id, safe="") + "/members", {
            "command_id": command_id, "run_ids": run_ids})

    def input(self, run_id: str, message: Message, command_id: str) -> RunSnapshot:
        return self._json(self._run_path(run_id) + "/input", {
            "command_id": command_id, "message": message,
        })

    def control(self, run_id: str, operation: str, command_id: str,
                *, expected_revision: int | None = None) -> RunSnapshot:
        if operation not in {"pause", "resume", "cancel"}:
            raise ValueError(f"Unknown Run control: {operation}")
        request = {"command_id": command_id}
        if expected_revision is not None:
            request["expected_revision"] = expected_revision
        return self._json(self._run_path(run_id) + "/" + operation, request)

    def domain_state(self, scope: Scope, session_id: str) -> RunDomainControlState:
        query = {**scope, "session_id": session_id}
        return self._json("/v1/run-domains/state?" + urlencode(query))

    def domain_states(self, sessions: list[dict]) -> list[RunDomainControlState]:
        return self._json("/v1/run-domains/states", sessions)

    def control_domain(self, scope, session_id, action, command_id, *, expected_revision=None):
        request = {"scope": scope, "session_id": session_id, "action": action, "command_id": command_id}
        if expected_revision is not None:
            request["expected_revision"] = expected_revision
        return self._json("/v1/run-domains/control", request)

    def interrupt_domain(self, scope: Scope, session_id: str, interruption: RunDomainInterruption,
                         command_id: str, *, expected_revision: int) -> RunDomainControlState:
        if interruption is None:
            raise ValueError("Use resume to clear a domain interruption")
        request: RunDomainInterruptionRequest = {
            "command_id": command_id, "scope": scope, "session_id": session_id,
            "expected_revision": expected_revision, "interruption": interruption}
        return self._json("/v1/run-domains/interruption", request)

    def pending_tools(self, run_id: str):
        return self._json(self._run_path(run_id) + "/tools")

    def tool_history(self, scope, session_id, *, name=None, before=None, limit=20, exclude_observers=False):
        query = {"user_id": scope["user_id"], "workspace_id": scope["workspace_id"],
                 "session_id": session_id, "limit": limit, "exclude_observers": str(exclude_observers).lower()}
        query.update({key: value for key, value in (("name", name), ("before", before)) if value is not None})
        return self._json("/v1/runs/tool-history?" + urlencode(query))

    def read_tool_call(self, run_id, tool_call_id):
        return self._json(self._run_path(run_id) + "/tools/" + quote(tool_call_id, safe=""))

    def tool_statistics(self, scope, session_id, *, name=None, exclude_observers=False):
        query = {"user_id": scope["user_id"], "workspace_id": scope["workspace_id"],
                 "session_id": session_id, "exclude_observers": str(exclude_observers).lower()}
        if name is not None:
            query["name"] = name
        return self._json("/v1/runs/tool-history/stats?" + urlencode(query))

    def model_dependencies(self, waiting_run_id, tool_call_id, run_ids):
        return self._json(self._run_path(waiting_run_id) + "/model-dependencies",
                          {"tool_call_id": tool_call_id, "run_ids": list(run_ids)})

    def update_budget(self, run_id, budget, command_id, *, expected_revision=None):
        payload = {"command_id": command_id, "budget": budget}
        if expected_revision is not None:
            payload["expected_revision"] = expected_revision
        return self._json(self._run_path(run_id) + "/budget", payload)

    def update_model(self, run_id, model, command_id, *, fallback_models=(), expected_revision=None):
        payload = {"command_id": command_id, "model": model, "fallback_models": list(fallback_models)}
        if expected_revision is not None:
            payload["expected_revision"] = expected_revision
        return self._json(self._run_path(run_id) + "/model", payload)

    def update_context_policy(self, run_id, context_policy, command_id, *, expected_revision=None):
        payload = {"command_id": command_id, "context_policy": context_policy}
        if expected_revision is not None:
            payload["expected_revision"] = expected_revision
        return self._json(self._run_path(run_id) + "/context-policy", payload)

    def tool_result(self, run_id: str, result: ToolResult, command_id: str) -> RunSnapshot:
        return self._json(self._run_path(run_id) + "/tool-results", {
            "command_id": command_id, "result": result,
        })

    def events(self, run_id: str, after: int = 0) -> list[RunEvent]:
        return list(self.iter_events(run_id, after))

    def iter_events(self, run_id: str, after: int = 0) -> Iterator[RunEvent]:
        """Read the Host's fixed history tail without retaining earlier events."""
        query = urlencode({"after": after, "follow": "false"})
        with self._open(self._run_path(run_id) + "/events?" + query, stream=True) as stream:
            yield from sse_events(stream)
