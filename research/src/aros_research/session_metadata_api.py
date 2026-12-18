"""Adapter for /v1/research/sessions/{id}/metadata; no execution side effects.

Parent dispatch hook, after its normal Session access check:
    if action == "metadata":
        return metadata_request(service, session_id, method, payload, command_id)

The parent already removes command_id from payload. GET reads metadata;
PATCH/POST accept title and/or archived plus expected_revision. Archive/restore
are archived=true/false. This adapter does not wake workers or send model input.
"""
from .session_metadata import SessionMetadata


def metadata_request(service, session_id, method, payload=None, command_id=None):
    from .api import ApiError
    metadata = SessionMetadata(service)
    if method == "GET":
        return metadata.get(session_id)
    if method not in {"PATCH", "POST"}:
        raise ApiError(405, "method_not_allowed", "Session metadata supports GET, PATCH and POST")
    changes = dict(payload or {})
    if "expected_revision" not in changes:
        raise ApiError(400, "invalid_request", "Provide the current metadata_revision as expected_revision")
    revision = changes.pop("expected_revision")
    return metadata.update(session_id, changes, expected_revision=revision, command_id=command_id)
