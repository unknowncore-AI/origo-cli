"""Exact sources explicitly attached to an authenticated human message."""
from contextlib import closing
from copy import deepcopy
import json

from ._storage import encoded, normalize_scope
from .client import UniverseClient
from .overview import _ref


def normalize(value):
    if value is None:
        return []
    if not isinstance(value, list):
        raise ValueError("Message sources must be a list")
    result, seen = [], set()
    for item in value:
        if not isinstance(item, dict) or set(item) - {"ref", "scope", "title", "location", "anchor"}:
            raise ValueError("Message sources contain exact ref, scope and optional title, location or anchor")
        scope = item.get("scope")
        if (not isinstance(scope, dict) or set(scope) - {"user_id", "workspace_id", "project_id"}
                or any(key in scope and scope[key] is not None and not isinstance(scope[key], str)
                       for key in ("user_id", "workspace_id", "project_id"))):
            raise ValueError("A source scope needs user_id and workspace_id")
        source = {"ref": _ref(item.get("ref")), "scope": normalize_scope(scope)}
        if item.get("title") is not None and not isinstance(item["title"], str):
            raise ValueError("A source title must be text")
        if "location" in item:
            location = item["location"]
            if (not isinstance(location, dict) or set(location) - {"ref", "pointer", "offset"}
                    or location.get("ref") != source["ref"]):
                raise ValueError("A source location needs the same exact ref as its source")
            if type(location.get("offset")) is not int or location["offset"] < 0:
                raise ValueError("A source location needs a nonnegative byte offset")
            if "pointer" in location:
                from .structured import _parts
                _parts(location["pointer"])
            source["location"] = deepcopy(location)
        if "anchor" in item:
            if not isinstance(item["anchor"], str):
                raise ValueError("A source anchor must be text")
            source["anchor"] = item["anchor"]
        key = encoded(source)
        if key not in seen:
            result.append(source)
            seen.add(key)
    return result


def validate(app, session, sources, *, project_access=None):
    from ..api import ApiError
    from ..human_identity import current_user_id
    from ..shared import ProjectAccess
    owner = normalize_scope(json.loads(session["scope"]))
    actor = current_user_id() or app.user_id or app.personal_user_id
    if app.user_id and owner["user_id"] != app.user_id:
        raise ApiError(403, "wrong_user", "The Session belongs to another user")
    shared = isinstance(project_access, ProjectAccess)
    if shared:
        access = project_access
        authorized = {"user_id": access.owner, "workspace_id": access.workspace, "project_id": access.project}
        if owner != authorized or access.role not in {"owner", "editor"} or actor != access.actor:
            raise ApiError(403, "wrong_project", "The source needs this Session's authenticated project access")
    elif actor is not None and actor != owner["user_id"]:
        raise ApiError(403, "wrong_user", "Sources require the Session owner's access")
    if not app.universe_executable:
        raise ApiError(503, "not_configured", "Message sources require Universe")
    universe = UniverseClient(app.data_dir / "universe", executable=app.universe_executable, storage=app.storage)
    verified = []
    for item in sources:
        scope = item["scope"]
        if any(scope[key] != owner[key] for key in ("user_id", "workspace_id")):
            raise ApiError(403, "wrong_scope", "Sources must belong to the authorized user workspace")
        if shared and scope.get("project_id") != owner["project_id"]:
            from . import KnowledgeService
            from .session_sources import source_scope
            with closing(KnowledgeService(universe, state_path=app.db_target("knowledge"))) as knowledge:
                saved = source_scope(knowledge, owner, session["id"], item["ref"]) if "id" in session else None
            if saved != scope:
                raise ApiError(403, "wrong_project", "This Session has not retained that exact source version")
        location = item.get("location", {})
        options = {"scope": scope, "offset": location.get("offset", 0), "limit": 1}
        if "pointer" in location:
            from .structured import read
            record = read(universe, item["ref"], pointer=location["pointer"], **options)["object"]
        else:
            record = universe.read(item["ref"], **options)["object"]
        if normalize_scope(record["scope"]) != scope:
            raise ValueError("The supplied scope must be the source version's actual owner scope")
        verified.append({"ref": record["ref"], "scope": record["scope"], "title": record["title"],
                         **{key: deepcopy(item[key]) for key in ("location", "anchor") if key in item}})
    return verified


def content(message, *, tools=None):
    result = deepcopy(message["content"])
    if message.get("sources"):
        from ..source_tools import available
        read = "read_source(ref=...)" if available(tools) else "knowledge(read)"
        result.append({"type": "text", "text": "Knowledge sources attached to this message. "
                       f"Expand exact versions with {read}; location selects a passage by ref, pointer and byte offset:\n"
                       + encoded(message["sources"])})
    return result


def bind(app, research, session_id, message):
    if not message.get("sources"):
        return
    from . import KnowledgeService
    from .session_sources import _bind_many
    scope = json.loads(research.store.require("research_sessions", session_id)["scope"])
    universe = UniverseClient(app.data_dir / "universe", executable=app.universe_executable, storage=app.storage)
    with closing(KnowledgeService(universe, state_path=app.db_target("knowledge"))) as knowledge:
        _bind_many(knowledge.db, scope, session_id, ((item["ref"], item["scope"]) for item in message["sources"]),
                   {"kind": "human_message", "message_id": message["id"]})


def recover(knowledge, research, scope, session_id):
    """Rebuild the receipt index only from verified, committed source metadata."""
    from .session_sources import _bind_many
    rows = research.store.all("""SELECT id,sources FROM research_messages
        WHERE session_id=:session AND actor='human' AND sources<>'[]' ORDER BY seq""", {"session": session_id})
    for row in rows:
        sources = json.loads(row["sources"])
        _bind_many(knowledge.db, scope, session_id, ((item["ref"], item["scope"]) for item in sources),
                   {"kind": "human_message", "message_id": row["id"]})
    from ..storage.sql import json_text
    conversation = json_text(research.db.dialect, "payload", "conversation")
    inherited = research.store.one(f"SELECT {conversation} AS conversation FROM research_inherited_context WHERE session_id=:session",
                                   {"session": session_id})
    if inherited and inherited["conversation"]:
        for message in json.loads(inherited["conversation"]):
            if message.get("actor") != "human":
                continue
            sources = message.get("sources", [])
            if isinstance(sources, str):
                sources = json.loads(sources)
            _bind_many(knowledge.db, scope, session_id, ((item["ref"], item["scope"]) for item in sources),
                       {"kind": "inherited_human_message", "message_id": message["id"]})
