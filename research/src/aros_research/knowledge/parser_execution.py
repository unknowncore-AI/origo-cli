"""Observe one frozen parser process through the existing Execution owner."""
from dataclasses import asdict
import json

from ..client import HarnessError
from ._storage import identity
from .parse_result import normalize_result


def plan(source_ref, scope, parser, limits, *, operation_key, text_state=None):
    body = {"source_ref": source_ref, "scope": scope, "parser": parser, "limits": asdict(limits)}
    if text_state is not None:
        body["text_state"] = text_state
    return {"execution_id": "knowledge-parse-" + identity([operation_key, body]), **body}


def resume(gateway, request, *, source_ref, scope, failure, operation_key):
    if "source_ref" not in request:
        body = json.loads(request["stdin"])
        request = {"execution_id": request["execution_id"], "source_ref": source_ref, "scope": scope,
                   "parser": body["parser"], "limits": body["limits"]}
        if body.get("text_state") is not None:
            request["text_state"] = body["text_state"]
    receipt = gateway.start_knowledge_parse(request)
    status = receipt["status"]
    if status == "unknown":
        return None
    failed_output = (status == "completed" and failure.get("execution_id") == request["execution_id"]
                     and failure.get("execution_status") == "completed")
    if status in {"failed", "timed_out", "cancelled"} or failed_output:
        request = {**request, "execution_id": "knowledge-parse-" + identity([operation_key, request])}
        receipt = gateway.start_knowledge_parse(request)
    return request if receipt["status"] in {"queued", "running", "paused", "completed"} else None


def advance(gateway, request, *, source_ref, scope):
    execution_id = request["execution_id"]
    body = request if "source_ref" in request else json.loads(request["stdin"])
    parser = body["parser"]

    def failed(status, message, **details):
        code = "parser_timeout" if status == "timed_out" else "parser_process"
        return {"status": "parse_failed", "text": "", "parser": parser,
                "error": {"code": code, "message": message, "execution_id": execution_id,
                          "execution_status": status, **details}}

    try:
        receipt = gateway.execution(execution_id)
    except HarnessError as error:
        if error.status != 404:
            raise
        if "source_ref" in request:
            submitted = request
        else:
            submitted = {"execution_id": execution_id, "source_ref": source_ref, "scope": scope,
                         "parser": body["parser"], "limits": body["limits"]}
            if body.get("text_state") is not None:
                submitted["text_state"] = body["text_state"]
        try:
            receipt = gateway.start_knowledge_parse(submitted)
        except HarnessError as rejection:
            code = rejection.error.get("code")
            if rejection.error.get("retryable") is not False or code not in {
                "universe_unconfigured", "scope_mismatch", "user_scope_mismatch", "unsupported"
            }:
                raise
            return failed("rejected", str(rejection), host_code=code)
    status = receipt["status"]
    if status in {"queued", "running", "paused"}:
        return None

    if status != "completed" or receipt.get("exit_code") != 0:
        return failed(status, receipt.get("error") or f"Parser execution {status}; exit code {receipt.get('exit_code')}")
    if receipt.get("stdout_truncated"):
        return failed(status, "Parser output was truncated; the retained execution has the original receipt")

    output, offset = bytearray(), 0
    while True:
        page = gateway.execution_output(execution_id, offset=offset, max_bytes=1024 * 1024)
        output.extend(page["data"])
        if page["next_offset"] >= page["total_bytes"]:
            break
        if page["next_offset"] <= offset:
            return failed(status, "Parser output ended before its retained byte count")
        offset = page["next_offset"]
    try:
        return normalize_result(json.loads(output.decode("utf-8")))
    except (UnicodeError, ValueError) as error:
        return failed(status, str(error)[:1000])
