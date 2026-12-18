"""Bind material paths to the same user root and Session directory as tools."""
from pathlib import Path
import os
from urllib.parse import unquote

from .knowledge._storage import visible_scope


def material_workspace(application, scope, *, session_id=None, working_directory=None):
    """Bind HTTP material reads to a Session, or the standalone user workspace."""
    root = Path(application.gateway.capabilities()["workspace_root"]).resolve()
    if session_id is None:
        return root, working_directory if working_directory is not None else "."
    import json

    with application.service() as research:
        session = research.store.require("research_sessions", session_id)
        if not visible_scope(scope, json.loads(session["scope"])):
            raise KeyError(session_id)
        directory = session["working_directory"]
        if Path(session["workspace_root"]).resolve() != root:
            raise ValueError("Session belongs to a different research workspace")
    if working_directory is not None and working_directory != directory:
        raise ValueError("working_directory must match the selected Session")
    return root, directory


def source_path(value, workspace_root, working_directory=".", *, resolve=True, gateway=None):
    root = Path(workspace_root).resolve()
    value = str(value)
    if value.startswith("workspace:///"):
        path = root / unquote(value[len("workspace:///"):], errors="strict")
    else:
        path = root / working_directory / value
    if gateway is not None and (value.startswith("/") or Path(value).is_absolute()) and not path.is_relative_to(root):
        path = root / gateway.resolve_file_path(value)
    path = path.resolve() if resolve else Path(os.path.abspath(path))
    if not path.is_relative_to(root):
        raise ValueError("Knowledge source must be inside the user workspace")
    return path


def bind_sources(sources, workspace_root, working_directory=".", *, gateway=None):
    result = []
    for source in sources:
        if isinstance(source, str):
            source = {"url": source} if source.startswith(("http://", "https://")) else {"path": source}
        source = dict(source)
        if "path" in source:
            source["path"] = str(source_path(source["path"], workspace_root, working_directory, gateway=gateway))
        result.append(source)
    return result


def interpretation_spec(application, scope, session_id, command_id):
    """Use the selected Session's Knowledge model without borrowing another allowance."""
    if session_id is None:
        # Standalone imports use durable user tasks after parsing. They select
        # the user's configuration at admission, including after a later setup.
        return None
    import json
    from .core.allowance import register, sync
    from .core.context_policy import configuration as context_configuration
    from .core.models import resolve
    from .knowledge.automatic import owner_spec

    with application.service() as research:
        with research.store.transaction(session_id):
            session = research.store.require("research_sessions", session_id)
            execution_scope = json.loads(session["scope"])
            if not visible_scope(scope, execution_scope):
                raise KeyError(session_id)
            parent = {"scope": execution_scope,
                "domain": {"kind": "research_task", "id": command_id, "session_id": session_id},
                "workspace_root": session["workspace_root"], "working_directory": session["working_directory"],
                "context_policy": context_configuration(research, session_id)["context_policy"],
                "model": json.loads(session["model"]), "budget_group_id": register(research, session_id)}
            spec = owner_spec(parent, command_id, lambda _parent, actor: resolve(research, session_id, actor))
        sync(research, session_id)
        return spec


def context_map(application, scope, session_id, *, workspace_root):
    from contextlib import closing
    from .context.knowledge_map import prepare
    from .knowledge import KnowledgeService
    from .support_api import SupportAPI

    if not application.has_domain("knowledge"):
        return None
    with closing(KnowledgeService(SupportAPI(application).universe(scope),
            state_path=application.db_target("knowledge"), workspace_root=workspace_root)) as knowledge:
        return prepare(knowledge, scope=scope, session_id=session_id)


def prepare_overview(application, knowledge, scope, payload, command_id):
    return _prepare_material_work(application, knowledge, scope, payload, command_id, kind="overview")


def prepare_synthesis(application, knowledge, scope, payload, command_id):
    return _prepare_material_work(application, knowledge, scope, payload, command_id, kind="synthesis")


def _prepare_material_work(application, knowledge, scope, payload, command_id, *, kind):
    from copy import deepcopy
    import json
    from .core.allowance import register, sync
    from .core.context_policy import configuration as context_configuration
    from .core.models import resolve
    from .knowledge.delegation import inquiry

    if not command_id:
        raise ValueError(f"A material {kind} needs a command_id")
    fields = ({"material_ref", "representation_ref", "detail"} if kind == "overview"
              else {"materials", "previous_ref"})
    if set(payload) - {"session_id", "question", "context", *fields}:
        raise ValueError(f"{kind} accepts a Session and material references, not execution configuration")
    operation = "material_" + kind
    action = "overview" if kind == "overview" else "synthesize"
    session_id = payload.get("session_id")
    if session_id is None:
        request = {key: value for key, value in payload.items() if key != "session_id"}
        return knowledge.user_tasks().prepare(scope=scope, operation_id=command_id,
                                              kind=kind, request=request)
    request = {"scope": scope, **deepcopy(payload)}
    with application.service() as research:
        with research.store.transaction(session_id, command_id=command_id):
            session = research.store.require("research_sessions", session_id)
            current_scope = json.loads(session["scope"])
            receipt = research.store.one("SELECT operation,request FROM research_commands WHERE id=:id", {"id": command_id})
            if receipt and receipt["operation"] == operation:
                original = json.loads(receipt["request"])
                original_scope = original["scope"]
                if (scope not in (current_scope, original_scope) or any(
                        current_scope.get(key) != original_scope.get(key) for key in ("user_id", "workspace_id"))):
                    raise KeyError(session_id)
                # Project assignment can change; an acknowledged request keeps
                # its original inputs. replay() still compares every other field.
                request["scope"] = original_scope
            elif current_scope != scope:
                raise KeyError(session_id)
            research.lifecycle.ensure_active("session", session_id)
            saved = research.store.replay(command_id, operation, request)
            if saved is None:
                parent = {"scope": scope, "domain": {"kind": "research_task", "id": command_id, "session_id": session_id},
                    "workspace_root": session["workspace_root"], "working_directory": session["working_directory"],
                    "context_policy": context_configuration(research, session_id)["context_policy"],
                    "budget_group_id": register(research, session_id)}
                active_step = research.store.one("""SELECT id,loop_id FROM research_steps WHERE session_id=:session
                    AND status NOT IN ('committed','cancelled') ORDER BY ordinal DESC LIMIT 1""", {"session": session_id})
                if active_step:
                    parent["domain"].update(step_id=active_step["id"], loop_id=active_step["loop_id"])
                _, spec = inquiry(research, parent, {**payload, "action": action, "question": payload.get("question", "")},
                    command_id, [], lambda _spec, actor: resolve(research, session_id, actor))
                saved = {"spec": spec, "model_event_cursor": research.store.event_cursor(session_id)}
                research.store.remember(command_id, operation, request, saved)
        if kind == "overview":
            from .knowledge.overview_access import bind_sources
        else:
            from .knowledge.synthesis_access import bind_sources
        bind_sources(knowledge, research, saved["spec"], payload)
        sync(research, session_id)
    spec = saved["spec"]
    if kind == "synthesis":
        return knowledge.prepare_synthesis(payload["materials"], question=payload["question"],
            scope=spec["scope"], operation_id=command_id, spec=spec,
            request_context=spec["messages"][1]["content"], previous_ref=payload.get("previous_ref"),
            model_event_cursor=saved.get("model_event_cursor"))
    return knowledge.prepare_overview(payload["material_ref"], payload.get("representation_ref"),
        scope=spec["scope"], operation_id=command_id, spec=spec, request_context=spec["messages"][1]["content"],
        detail=payload.get("detail", "overview"), model_event_cursor=saved.get("model_event_cursor"))
