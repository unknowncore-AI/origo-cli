"""Attribute delivered source reads; catalog refreshes never imply attention."""
from __future__ import annotations

import logging
import json

from sqlalchemy.exc import DBAPIError

from ..api import ApiError
from ..human_identity import current_user_id
from ._storage import encoded

log = logging.getLogger(__name__)


def human_session_scope(research, scope, session_id, *, exact_scope):
    session = research.store.require("research_sessions", session_id)
    current = json.loads(session["scope"])
    if (any(current.get(key) != scope.get(key) for key in ("user_id", "workspace_id"))
            or (exact_scope and current != scope)):
        raise KeyError(session_id)
    return current


def reference_scope_for_human(application, knowledge, scope, session_id):
    if session_id is None:
        return None
    from .session_sources import source_scope

    with application.service() as research:
        human_session_scope(research, scope, session_id, exact_scope=knowledge.exact_scope)
    return lambda ref: source_scope(knowledge, scope, session_id, ref) or scope


def entries_for_human(application, knowledge, scope, payload):
    from .session_sources import _bind, _records

    session_id = payload.pop("session_id", None)
    resolve = reference_scope_for_human(application, knowledge, scope, session_id)
    page = knowledge.collection_entries(scope=resolve(payload["ref"]) if resolve else scope, **payload)
    if session_id is not None:
        source = {"kind": "collection_entries", "ref": page["ref"], "path": page["path"]}
        for ref, owner in _records("entries", page):
            _bind(knowledge.db, scope, session_id, ref, owner, source)
    return page


def annotate_read(activity, page, scope):
    from .activity import material_ref

    reference = material_ref(page["object"])
    summary = activity.summaries([reference], scope=scope)[encoded(reference)]
    return {**page, "object": {**page["object"], "activity": summary}}


def record_read(knowledge, page, *, scope, operation_id, session_id=None,
                run_id=None, reader_id=None, annotate=False, summary_scope=None):
    from .activity import KnowledgeActivity

    try:
        activity = KnowledgeActivity(knowledge)
        activity.record_read(page, scope=scope, operation_id=operation_id,
                             session_id=session_id, run_id=run_id, reader_id=reader_id)
        if annotate:
            page = annotate_read(activity, page, summary_scope or scope)
    except DBAPIError:
        # Attention is a derived signal. Its storage outage cannot withdraw a
        # successfully delivered research source or invent a successful count.
        log.warning("Knowledge reading activity could not be persisted", exc_info=True)
    return page


def read_for_human(application, knowledge, scope, payload, command_id):
    track = payload.pop("track_read", False)
    session_id = payload.pop("session_id", None)
    if type(track) is not bool:
        raise ApiError(400, "invalid_request", "track_read must be boolean")
    if track and (not isinstance(command_id, str) or not command_id.strip()):
        raise ApiError(400, "invalid_request", "A tracked reading needs its reading command_id")
    activity_scope = scope
    if session_id is None:
        page = knowledge.read_source(scope=scope, **payload)
    else:
        from .session_sources import read_source

        with application.service() as research:
            activity_scope = human_session_scope(research, scope, session_id, exact_scope=knowledge.exact_scope)
            page = read_source(knowledge, research, scope=scope,
                               session_id=session_id, **payload)
    # The text reader renders text. Fetching a binary page to inspect metadata
    # does not mean the human viewed that PDF, image or video.
    summary_scope = scope if knowledge.exact_scope else {
        key: scope[key] for key in ("user_id", "workspace_id")}
    if track and page.get("text"):
        page = record_read(knowledge, page, scope=activity_scope, operation_id=command_id,
                           session_id=session_id,
                           reader_id="human:" + (current_user_id() or scope["user_id"]),
                           annotate=True, summary_scope=summary_scope)
    else:
        from .activity import KnowledgeActivity

        try:
            page = annotate_read(KnowledgeActivity(knowledge), page, summary_scope)
        except DBAPIError:
            log.warning("Knowledge reading activity could not be loaded", exc_info=True)
    return page
