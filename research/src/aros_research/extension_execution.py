from __future__ import annotations

import json
from pathlib import Path
import sys
import time
import traceback

from aros_extensions import PackageConflict, PackageError, PackageUnavailable

from .client import HarnessError
from .maintenance import interruption_requested


class ExtensionExecutionError(HarnessError):
    def __init__(self, receipt, message, *, source_error_kind=None):
        details = {key: receipt.get(key) for key in ("execution_id", "status", "exit_code")}
        if source_error_kind is not None:
            details["source_error_kind"] = source_error_kind
        super().__init__(502, {
            "code": "extension_source_failed", "message": message,
            "details": details,
        })


def _output(gateway, execution_id, *, stream="stdout"):
    output, offset = bytearray(), 0
    while True:
        page = gateway.execution_output(execution_id, stream=stream, offset=offset, max_bytes=1024 * 1024)
        output.extend(page["data"])
        if page["next_offset"] >= page["total_bytes"]:
            return output.decode("utf-8", errors="replace")
        if page["next_offset"] <= offset:
            raise PackageError(f"Extension preparation returned incomplete {stream}")
        offset = page["next_offset"]


def execute(gateway, workspace, arguments, *, command_id=None, run_id=None, tool_call_id=None):
    workspace = str(Path(workspace).resolve())
    body = {"workspace": workspace, "arguments": arguments, "command_id": command_id}
    if run_id is not None:
        receipt = gateway.prepare_extension_source(run_id, tool_call_id)
        execution_id = receipt["execution_id"]
    else:
        try:
            receipt = gateway.prepare_user_extension_source(arguments, command_id=command_id)
        except HarnessError as error:
            if error.status == 409:
                raise PackageConflict("command_id belongs to another extension source operation") from error
            raise
        execution_id = receipt["execution_id"]
    if run_id is not None and receipt["status"] in {"queued", "running", "paused"}:
        return None
    while receipt["status"] in {"queued", "running"}:
        if interruption_requested():
            raise HarnessError(503, {
                "code": "maintenance", "message": "Service is restarting; the extension task is retained.",
                "retryable": True,
                "details": {"execution_id": execution_id, "status": receipt["status"]},
            })
        time.sleep(0.1)
        receipt = gateway.execution(execution_id)
    if receipt["status"] != "completed" or receipt.get("exit_code") != 0:
        if receipt["status"] in {"failed", "completed"}:
            exit_code = receipt.get("exit_code")
            reason = f" (exit code {exit_code})" if exit_code is not None else ""
            raise ExtensionExecutionError(receipt, f"Extension source task failed{reason}. See task output for details.")
        raise PackageError(f"Extension source task is {receipt['status']}")
    if receipt.get("stdout_truncated"):
        raise ExtensionExecutionError(receipt, "Extension source task exceeded its retained output size.")
    try:
        response = json.loads(_output(gateway, execution_id))
    except (ValueError, PackageError) as error:
        raise ExtensionExecutionError(receipt, "Extension source task did not return a complete result.") from error
    if not isinstance(response, dict) or not ("result" in response or "error" in response):
        raise ExtensionExecutionError(receipt, "Extension source task did not return a complete result.")
    if response.get("request") != body:
        raise PackageConflict("command_id belongs to another extension source operation")
    if error := response.get("error"):
        if error["kind"] == "unavailable":
            raise ExtensionExecutionError(receipt, error["message"], source_error_kind=error["kind"])
        kind = PackageConflict if error["kind"] == "conflict" else PackageError
        raise kind(error["message"])
    return response["result"]


def main():
    from .extensions import source_action

    execution = json.load(sys.stdin)
    body = execution.get("request", execution)
    response = {"request": body}
    try:
        response["result"] = source_action(execution["workspace"], body["arguments"],
            command_id=body["command_id"],
            source_workspace=body["workspace"] if execution["workspace"] != body["workspace"] else None)
    except PackageError as error:
        if error.__cause__ is not None:
            traceback.print_exception(error, file=sys.stderr)
        response["error"] = {
            "kind": ("conflict" if isinstance(error, PackageConflict) else
                     "unavailable" if isinstance(error, PackageUnavailable) else "invalid_request"),
            "message": str(error),
        }
    print(json.dumps(response, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
