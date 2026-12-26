"""Local research-domain adapter. The Rust host remains the execution owner."""
from __future__ import annotations

from contextlib import closing, contextmanager
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import logging
import os
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlsplit

from .client import HarnessError
from .database import StorageConfig, connect
from .knowledge import UniverseError
from .http_body import BodyError, read_body
from .ttcs import Conflict, NotReady

LOG = logging.getLogger(__name__)
PREFIX = "/v1/research"


class ApiError(ValueError):
    def __init__(self, status: int, code: str, message: str):
        self.status, self.code = status, code
        super().__init__(message)


class ResearchApplication:
    def __init__(self, data_dir: str | Path, gateway, *, wake=None, universe_executable=None, user_id=None,
                 personal_user_id=None, storage: StorageConfig | None = None):
        self.data_dir = Path(data_dir)
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.gateway = gateway
        self._prepared_session_areas = set()
        self.wake = wake or (lambda _: None)
        self.universe_executable = universe_executable
        self.user_id = os.environ.get("AROS_USER_ID") if user_id is None else user_id
        self.personal_user_id = (os.environ.get("AROS_PERSONAL_USER_ID")
                                 if personal_user_id is None else personal_user_id)
        self.storage = storage or StorageConfig.from_environment()
        from .storage.transfer import assert_import_complete
        assert_import_complete(self.data_dir, self.storage)
        from .core.store import ResearchStore
        with closing(connect(self.db_target("research"))) as db:
            ResearchStore(db)

    def db_target(self, domain):
        return self.storage.target(self.data_dir / (domain + ".sqlite"), domain)

    def has_domain(self, domain):
        target = self.db_target(domain)
        if self.storage.kind == "sqlite":
            return target.local_path.is_file()
        with closing(connect(target)) as db:
            return db.execute("SELECT to_regclass(:table)",
                              {"table": target.schema + ".alembic_version"}).fetchone()[0] is not None

    def memory(self):
        from .memory import ResearchMemory
        from .support_api import SupportAPI
        support = SupportAPI(self)
        return ResearchMemory(support.universe(), support.dreaming())

    def tool_handlers(self, service):
        from .tools import ResearchTools
        from .support_api import SupportAPI
        return ResearchTools(self.data_dir, self.gateway, service,
                             universe_executable=self.universe_executable, storage=self.storage,
                             on_run_observed=SupportAPI(self).recover_run).handlers()

    def default_tools(self):
        from .tools import TTCS_TOOL
        from .knowledge.request_tool import KNOWLEDGE_REQUEST_TOOL
        from .source_tools import READ_SOURCE_TOOL
        from .extension_actions import EXTENSIONS_TOOL
        tools = self.gateway.capabilities()["tools"] + [TTCS_TOOL, EXTENSIONS_TOOL]
        if self.universe_executable:
            tools.extend([KNOWLEDGE_REQUEST_TOOL, READ_SOURCE_TOOL])
        return tools

    def prepare_session_areas(self, service, session_id):
        """Prepare declared support areas when opening an older Session."""
        from .workspace_layout import support_directory
        from pathlib import PurePosixPath
        session = service.store.require("research_sessions", session_id)
        key = (session_id, session["workspace_root"], session["session_directory"], session["working_directory"])
        ensure = getattr(self.gateway, "ensure_directory", None)
        if key in self._prepared_session_areas or ensure is None:
            return
        if service.lifecycle.get("session", session_id)["deleted_at"]:
            return
        ready = True
        areas = {kind: support_directory(session_id, kind, session_root=session["session_directory"])
                 for kind in ("memory", "scaling")}
        areas["resources"] = (PurePosixPath(session["working_directory"]) / "resources").as_posix()
        for kind, path in areas.items():
            try:
                ensure(path)
            except (HarnessError, OSError) as error:
                ready = False
                LOG.warning("Session %s %s area preparation failed: %s", session_id, kind, error)
        if ready:
            self._prepared_session_areas.add(key)

    @contextmanager
    def service(self):
        from .core import ResearchService
        db = connect(self.db_target("research"))
        try:
            shared_context = (lambda scope, *, task=None: self.memory().shared_context(scope, task=task)) if self.universe_executable else None
            from .long_memory_access import selected
            from .knowledge_access import context_map
            from .support_lifecycle import refresh as support_work
            from .support_controls import control as support_control
            from .knowledge.model_binding import bind_pending
            service = ResearchService(db, self.gateway,
                                  shared_context=shared_context,
                                  history_context=(lambda session_id, **kwargs: selected(self, session_id, **kwargs)) if self.universe_executable else None,
                                  knowledge_context=(lambda scope, session_id, **kwargs: context_map(self, scope, session_id, **kwargs)) if self.universe_executable else None,
                                  tool_catalog=self.default_tools,
                                  support_work=lambda service, session, loop, **selection:
                                      support_work(self, service, session, loop, **selection),
                                  support_control=lambda service, session, action, command, **owner:
                                      support_control(self, service, session, action, command, **owner),
                                  bind_deferred_models=lambda session_id, cursor:
                                      bind_pending(self.db_target("knowledge"), session_id, cursor)
                                      if self.has_domain("knowledge") else None)
            if self.universe_executable:
                from .observers.recovery import recover
                service.observer_recovery = lambda snapshot, checkpoint: recover(self, service, snapshot, checkpoint)
            yield service
        finally:
            db.close()

    @staticmethod
    def maintenance_read(method, target):
        if method != "GET":
            return False
        path = urlsplit(target).path
        if not path.startswith(PREFIX + "/"):
            return False
        parts = [unquote(part) for part in path[len(PREFIX) + 1:].split("/")]
        if len(parts) >= 3 and parts[0] == "projects" and parts[2] == "shared":
            parts = parts[3:]
        return (parts == ["sessions"] or
                len(parts) == 2 and parts[0] == "sessions" or
                len(parts) == 3 and parts[0] == "sessions" and parts[2] in {"messages", "events", "usage", "runs"} or
                len(parts) == 4 and parts[0] == "sessions" and parts[2] == "steps")

    def dispatch(self, method: str, target: str, body=None, *, project_access=None, read_only=False):
        url = urlsplit(target)
        if method == "GET" and url.path == "/health":
            health = {"status": "ready", "component": "research", "protocol": 1}
            if os.environ.get("AROS_INSTANCE_ID"):
                health["instance_id"] = os.environ["AROS_INSTANCE_ID"]
            return health
        if not url.path.startswith(PREFIX + "/"):
            raise ApiError(404, "not_found", "No such research endpoint")
        parts = [unquote(part) for part in url.path[len(PREFIX) + 1:].split("/")]
        messages = method == "GET" and len(parts) >= 3 and parts[-3] == "sessions" and parts[-1] == "messages"
        query = parse_qs(url.query, keep_blank_values=messages)
        from .loop_compat import metadata
        if len(parts) >= 3 and parts[-1] == "cycles":
            parts[-1] = "loops"
        query = metadata(query)
        if len(parts) >= 3 and parts[0] == "projects" and parts[2] == "shared":
            from .shared import dispatch
            return dispatch(self, method, parts[1], parts[3:], query, body, project_access, read_only=read_only)
        payload = metadata(dict(body or {}))
        command_id = payload.pop("command_id", None)
        if self.user_id:
            if "scope" in payload:
                scope = dict(payload["scope"])
                if scope.get("user_id", self.user_id) != self.user_id:
                    raise ApiError(403, "wrong_user", "Research scope belongs to another user")
                scope["user_id"] = self.user_id
                payload["scope"] = scope
            if query.get("user_id", [self.user_id]) != [self.user_id]:
                raise ApiError(403, "wrong_user", "Research scope belongs to another user")
            if method == "GET" and (parts in (["sessions"], ["projects"], ["groups"], ["messages", "search"])
                                    or parts[0] in {"dreaming", "knowledge", "ttcs"}):
                query["user_id"] = [self.user_id]
        if parts == ["seedenv"]:
            from .seedenv_api import dispatch
            workspace = self.gateway.capabilities()["workspace_root"]
            return dispatch(self, workspace, method, query, payload, command_id)
        if parts == ["extensions"]:
            from .extension_api import dispatch
            workspace = self.gateway.capabilities()["workspace_root"]
            return dispatch(self, workspace, method, query, payload, command_id)
        if parts[0] in {"ttcs", "dreaming", "universe", "knowledge"}:
            from .support_api import SupportAPI
            return SupportAPI(self).dispatch(method, parts, query, payload, command_id)
        if parts[0] in {"notifications", "notification-channels", "notification-deliveries"}:
            from .notifications.api import dispatch
            return dispatch(self, method, parts, query, payload)
        with self.service() as service:
            if parts == ["model-defaults"]:
                from .core.model_defaults import configure, read
                user_id = (query.get("user_id", [self.user_id])[0] if method == "GET"
                           else payload.pop("user_id", self.user_id))
                if self.user_id is not None and user_id != self.user_id:
                    raise ApiError(403, "wrong_user", "Model defaults belong to another user")
                if method == "GET":
                    return read(service, user_id)
                if method == "POST":
                    return configure(service, user_id=user_id, command_id=command_id, **payload)
                raise ApiError(405, "method_not_allowed", "Model defaults support GET and POST")
            if parts == ["statistics"] and method == "GET":
                from .statistics import research_statistics
                return research_statistics(service, self.user_id)
            if parts == ["scheduled-tasks", "execute"] and method == "POST":
                from .scheduled_tasks import execute
                return execute(self, service, command_id=command_id, **payload)
            if parts == ["legacy", "v08", "continuation"] and method == "POST":
                from .knowledge_access import source_path
                from .legacy_continuation import continue_v08
                root = self.gateway.capabilities()["workspace_root"]
                source = source_path(payload.pop("source"), root, resolve=False, gateway=self.gateway)
                runtime_source = payload.pop("runtime_source", None)
                if runtime_source is not None:
                    runtime_source = source_path(runtime_source, root, resolve=False, gateway=self.gateway)
                payload.pop("workspace_root", None)
                return continue_v08(service, source, workspace_root=root,
                                    runtime_source=runtime_source, command_id=command_id, **payload)
            if parts == ["project-summaries"] and method == "POST":
                return service.organization.project_summaries(**payload)
            from .views import conversation, session_view, step_view
            if len(parts) == 3 and parts[0] in {"projects", "sessions"} and parts[2] == "purge":
                from .purge import ResearchPurge
                owner = ResearchPurge(self, service)
                kind = "project" if parts[0] == "projects" else "session"
                if method == "GET":
                    return owner.get(kind, parts[1])
                if method == "POST":
                    return owner.request(kind, parts[1], command_id=command_id, **payload)
                raise ApiError(405, "method_not_allowed", "Permanent deletion supports GET and POST")
            if method != "GET" and len(parts) > 1 and parts[0] in {"projects", "sessions"}:
                from .purge import ensure_not_purging
                ensure_not_purging(service, "project" if parts[0] == "projects" else "session", parts[1])
            if parts == ["messages", "search"] and method == "GET":
                from .message_search import search
                scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                return search(service, scope=scope, query=query.get("query", [None])[0],
                              session_id=query.get("session_id", [None])[0],
                              project_filter=query.get("project_filter", ["all"])[0],
                              archive=query.get("archive", ["all"])[0], life=query.get("life", ["active"])[0],
                              limit=int(query.get("limit", ["50"])[0]), cursor=query.get("cursor", [None])[0])
            if len(parts) == 3 and parts[0] in {"projects", "sessions"} and parts[2] == "lifecycle":
                from .lifecycle import lifecycle_request
                kind = "project" if parts[0] == "projects" else "session"
                result = lifecycle_request(service, kind, parts[1], method, payload, command_id)
                if method == "POST":
                    for session_id in result["affected_session_ids"]:
                        self.wake(session_id)
                return result
            if parts[0] in {"projects", "groups"}:
                organization = service.organization
                if len(parts) == 3 and parts[0] == "groups" and parts[2] in {"messages", "control", "controls"}:
                    from .group_commands import group_request
                    result = group_request(service, parts[1], parts[2], method, payload, command_id, query)
                    if method == "POST":
                        for delivery in result["deliveries"]:
                            self.wake(delivery["session_id"])
                    return result
                if len(parts) == 1 and method == "GET":
                    scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                    return organization.list(parts[0], scope=scope, limit=int(query.get("limit", ["100"])[0]),
                                             after=query.get("after", [""])[0], life=query.get("life", ["active"])[0],
                                             query=query.get("query", [""])[0])
                if len(parts) == 2 and method == "GET":
                    if parts[0] == "projects":
                        return organization.project(parts[1])
                    return organization.group(parts[1], revision=int(query["revision"][0]) if "revision" in query else None)
                if len(parts) in {1, 2} and method == "POST":
                    kind = "project" if parts[0] == "projects" else "group"
                    if len(parts) == 2:
                        payload[kind + "_id"] = parts[1]
                    result = getattr(organization, "save_" + kind)(command_id=command_id, **payload)
                    if kind == "group":
                        self.wake(None)
                    return result
                if len(parts) == 3 and parts[0] == "groups" and parts[2] == "exchange" and method == "POST":
                    result = organization.exchange(parts[1], command_id=command_id, **payload)
                    for delivery in result["deliveries"]:
                        self.wake(delivery["session_id"])
                    return result
            if parts == ["sessions"]:
                if method == "GET":
                    scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                    return service.list_sessions(scope=scope or None, status=query.get("status", [None])[0],
                                                 limit=int(query.get("limit", ["100"])[0]),
                                                 cursor=query.get("cursor", [None])[0], query=query.get("query", [None])[0],
                                                 page=query.get("page", ["0"])[0] == "1", archive=query.get("archive", ["active"])[0],
                                                 life=query.get("life", ["active"])[0],
                                                 project_filter=query.get("project_filter", ["all"])[0])
                if method == "POST":
                    view = query.get("view", ["full"])[0]
                    if view not in {"full", "receipt"}:
                        raise ApiError(400, "invalid_request", "Choose full or receipt for Session creation")
                    goal = payload.pop("goal")
                    if "tools" not in payload:
                        payload["tools"] = self.default_tools()
                        payload["tool_policy"] = "host"
                    from .knowledge.human_sources import bind, validate
                    created = service.create_session(goal, command_id=command_id,
                        include_snapshot=False, **payload,
                        source_validator=lambda session, sources: validate(self, session, sources, project_access=project_access))
                    original = service.store.one("""SELECT * FROM research_messages
                        WHERE session_id=:session AND kind='original_goal' ORDER BY seq LIMIT 1""", {"session": created["id"]})
                    if original and json.loads(original["sources"]):
                        from .core.service import decoded
                        bind(self, service, created["id"], decoded(original, "content"))
                    if view == "receipt":
                        return created
                    return session_view(service, created["id"])
            if len(parts) >= 2 and parts[0] == "sessions":
                session_id = parts[1]
                action = parts[2] if len(parts) == 3 else None
                if len(parts) == 5 and parts[2] == "messages" and parts[4] == "retry" and method == "POST":
                    result = service.retry_reply(session_id, parts[3], command_id=command_id, **payload)
                    self.wake(session_id)
                    return result
                if action == "work" and method == "GET":
                    from .loop_work import read
                    return {"session_id": session_id, **read(service, session_id)}
                if action == "support-results" and method == "GET":
                    from .support_results import list_results
                    service.store.require("research_sessions", session_id)
                    return list_results(service, session_id, loop_id=query.get("loop_id", [None])[0],
                                        after=query.get("after", [None])[0], limit=int(query.get("limit", ["100"])[0]),
                                        result_id=query.get("result_id", [None])[0],
                                        catalog_limit=int(query["catalog_limit"][0]) if "catalog_limit" in query else None,
                                        origin_run_id=query.get("origin_run_id", [None])[0],
                                        kind=query.get("kind", [None])[0], view=query.get("view", ["full"])[0])
                if action == "project":
                    from .session_projects import project_request
                    return project_request(service, session_id, method, payload, command_id, user_id=self.user_id)
                if action == "access" and method == "GET":
                    from .workspace_layout import context_locations
                    self.prepare_session_areas(service, session_id)
                    session = service.store.require("research_sessions", session_id)
                    from .observers.access import require_run, visible_runs
                    if query.get("observer_run_id"):
                        require_run(self, service, session_id, query["observer_run_id"][0])
                    observer_ids = visible_runs(self, service, session_id, query.get("observer_run_ids", []))
                    return {"session_id": session_id, "scope": json.loads(session["scope"]),
                            "observer_run_ids": observer_ids,
                            "session_directory": session["session_directory"],
                            "working_directory": session["working_directory"],
                            "file_locations": context_locations(session["working_directory"], session["session_directory"],
                                                                session_id=session_id)}
                if action == "metadata":
                    from .session_metadata_api import metadata_request
                    return metadata_request(service, session_id, method, payload, command_id)
                if parts[2:] == ["instructions", "files"] and method == "POST":
                    from .instruction_files import sync
                    result = sync(service, session_id, **payload)
                    self.wake(session_id)
                    return {"session_id": session_id, "files": result}
                if action == "instructions" and method in {"GET", "POST"}:
                    from . import instruction_access
                    if method == "GET":
                        return instruction_access.read(service, session_id, target=query.get("target", [None])[0],
                            revision=int(query["revision"][0]) if "revision" in query else None)
                    result = instruction_access.revise(service, session_id, command_id=command_id,
                        source={"kind": "human", "reference": payload.pop("source", None)}, **payload)
                    self.wake(session_id)
                    return result
                if len(parts) == 2 and method == "GET":
                    from .core.execution_control import detail
                    if query.get("view") == ["progress"]:
                        from .views import progress
                        return detail(service, progress(service, session_id))
                    if not read_only:
                        self.prepare_session_areas(service, session_id)
                    return detail(service, session_view(service, session_id, view=query.get("view", ["full"])[0]))
                if action == "runs" and method == "GET" and len(parts) == 3:
                    from .trace_history import page
                    return page(service, session_id,
                        **{key: query[key][0] for key in ("section", "step_id", "loop_id", "run_id", "before", "after", "around") if key in query},
                        limit=int(query.get("limit", ["10"])[0]))
                if action == "usage" and method == "GET":
                    from .core.allowance import session_usage
                    return session_usage(service, session_id)
                if parts[2:3] == ["tool-history"] and method == "GET":
                    from . import trace_tools
                    if parts[3:] == ["stats"]:
                        return trace_tools.statistics(service, session_id, name=query.get("name", [None])[0])
                    if len(parts) == 3:
                        return trace_tools.page(service, session_id, name=query.get("name", [None])[0],
                            before=int(query["before"][0]) if "before" in query else None,
                            limit=int(query.get("limit", ["20"])[0]))
                    if len(parts) == 5:
                        return trace_tools.read(service, session_id, parts[3], parts[4])
                if action == "origin" and method == "GET":
                    from .history import inherited
                    service.store.require("research_sessions", session_id)
                    return inherited(service, session_id, native=query.get("native", ["0"])[0] == "1")
                if action == "forks" and method == "POST":
                    from .history import fork
                    result = fork(service, session_id, command_id=command_id, **payload)
                    return session_view(service, result["id"])
                if len(parts) == 4 and parts[2] == "steps" and method == "GET":
                    return step_view(service, session_id, parts[3], view=query.get("view", ["full"])[0])
                if len(parts) >= 3 and parts[2] in {"trajectory", "progress", "copilot"}:
                    from .observers.api import dispatch as observers
                    result = observers(self, service, method, session_id, parts[2:], query, payload, command_id)
                    if result is not None:
                        return result
                if parts[2:] == ["explanations", "export"] and method == "GET":
                    from .trajectory_export import read
                    return read(service, session_id, language=query.get("language", ["auto"])[0])
                if parts[2:] == ["explanations", "config"] and method in {"GET", "PUT"}:
                    from .step_explanations import configuration, configure
                    if method == "GET":
                        return configuration(service, session_id)
                    result = configure(service, session_id, command_id=command_id, **payload)
                    self.wake(None)
                    return result
                if len(parts) == 5 and parts[2] == "steps" and parts[4] == "explanations" and method == "GET":
                    from .step_explanations import read
                    return read(service, session_id, parts[3], language=query.get("language", [None])[0],
                                source_version=query.get("source_version", [None])[0])
                if len(parts) == 5 and parts[2] == "steps" and parts[4] == "explanations" and method == "POST":
                    from .progress.spectrum import refresh
                    result = refresh(service, session_id, parts[3], command_id=command_id, **payload)
                    self.wake(None)
                    return result
                if len(parts) == 6 and parts[2] == "steps" and parts[4:] == ["explanations", "source"] and method == "GET":
                    from .step_explanations import read_source
                    return read_source(service, session_id, parts[3], query["source_version"][0])
                if parts[2:] == ["execution-target"] and method in {"GET", "PUT"}:
                    from .core.execution_target import read, configure
                    return read(service, session_id) if method == "GET" else configure(service, session_id, payload)
                if parts[2:] == ["context-policy"] and method in {"GET", "POST"}:
                    from .core.context_policy import configuration, configure
                    if method == "GET":
                        return configuration(service, session_id)
                    result = configure(service, session_id, command_id=command_id, **payload)
                    self.wake(session_id)
                    return result
                if parts[2:] and parts[2] == "context":
                    from .context_recovery import ContextRecovery
                    recovery = ContextRecovery(self, service)
                    if len(parts) == 4 and method == "GET":
                        return recovery.get(session_id, parts[3])
                    if len(parts) == 3 and method == "GET":
                        return recovery.list(session_id, limit=int(query.get("limit", ["100"])[0]))
                    if len(parts) == 3 and method == "POST":
                        result = recovery.request(session_id, command_id=command_id, **payload)
                        self.wake(None)
                        return result
                if action == "messages" and method == "GET":
                    publication = query.get("publication_run_id")
                    response_step = query.get("response_step_id")
                    if response_step is not None and (len(response_step) != 1 or query.get("view") == ["outline"]):
                        raise ValueError("Select one response Step without an outline")
                    if publication is not None and (len(publication) != 1 or query.get("view") == ["outline"]):
                        raise ValueError("Select one publication Run without an outline")
                    if query.get("view") == ["outline"]:
                        from .views import conversation_outline
                        return conversation_outline(service, session_id,
                            before=int(query["before"][0]) if "before" in query else None,
                            limit=int(query.get("limit", ["80"])[0]))
                    return conversation(service, session_id,
                                        before=int(query["before"][0]) if "before" in query else None,
                                        after=int(query["after"][0]) if "after" in query else None,
                                        message_ids=query.get("message_ids"),
                                        publication_run_id=publication[0] if publication else None,
                                        response_step_id=response_step[0] if response_step else None,
                                        include_selections=query.get("include_selections") == ["true"],
                                        query=query.get("query", [None])[0],
                                        limit=int(query.get("limit", ["80"])[0]))
                if action == "mode" and method in {"GET", "POST"}:
                    from .core.modes import read, revise, view
                    if method == "POST":
                        result = revise(service, session_id, command_id=command_id, **payload)
                        self.wake(session_id)
                        return result
                    if "revision" in query:
                        return read(service, session_id, int(query["revision"][0]))
                    return view(service, session_id)
                if action == "events" and method == "GET":
                    if query.get("view") == ["cursor"]:
                        service.store.require("research_sessions", session_id)
                        return {"last_event_seq": service.store.event_cursor(session_id)}
                    return service.events(session_id, after=int(query.get("after", ["0"])[0]),
                                          limit=int(query.get("limit", ["200"])[0]))
                if action == "memory-sources" and method == "GET":
                    from .capture import sources
                    return sources(service, session_id)
                if len(parts) >= 3 and parts[2] == "spirit-memory":
                    from .spirit.memory_access import dispatch
                    return dispatch(self, service, session_id, method, parts[3:], query, payload, command_id)
                if parts[2:] == ["memory", "history"] and method == "GET":
                    from .long_memory.history_read import history_page
                    service.store.require("research_sessions", session_id)
                    return history_page(self.db_target("long_memory"), session_id,
                                        after=int(query.get("after", ["0"])[0]),
                                        limit=int(query.get("limit", ["50"])[0]))
                if parts[2:] == ["memory", "revisions"] and method == "POST":
                    from .long_memory_access import revise
                    return revise(self, service, session_id, command_id=command_id, **payload)
                if len(parts) == 6 and parts[2:4] == ["memory", "jobs"] and parts[5] == "input" and method == "POST":
                    from .long_memory_access import task_input
                    return task_input(self, service, session_id, parts[4], command_id=command_id, **payload)
                if parts[2:] == ["memory", "search"] and method == "POST":
                    from .long_memory_access import owner
                    service.store.require("research_sessions", session_id)
                    memory = owner(self)
                    return memory.select_memory(session_id, task=payload["query"],
                        limit=payload.get("limit", 20), max_tokens=payload.get("max_tokens", 8192))["retrieved_history"]
                if parts[2:] == ["memory", "source"] and method == "POST":
                    from .long_memory_access import read_source
                    from .views import decode
                    session = decode(service.store.require("research_sessions", session_id), "scope")
                    if payload["ref"].get("session_id") != session_id:
                        raise ApiError(404, "not_found", "No such historical source in this Session")
                    return read_source(self.data_dir, self.gateway, scope=session["scope"], storage=self.storage, **payload)
                if len(parts) == 5 and parts[2:4] == ["memory", "jobs"] and method in {"GET", "POST"}:
                    from .long_memory_access import job_action
                    if method == "POST" and (not command_id or "action" not in payload):
                        raise ApiError(400, "invalid_request", "A memory job operation needs action and command_id")
                    result = job_action(self, service, session_id, parts[4],
                                        payload.get("action") if method == "POST" else None, command_id=command_id,
                                        **({"child_after": query.get("child_after", [None])[0],
                                            "child_limit": int(query.get("child_limit", ["100"])[0])}
                                           if method == "GET" else {}))
                    if method == "POST":
                        self.wake(None)
                    return result
                if action == "memory" and method in {"GET", "POST"}:
                    from .long_memory_access import configure, view
                    if not self.universe_executable:
                        raise ApiError(503, "not_configured", "Long memory requires Universe publication")
                    if method == "POST":
                        configure(self, service, session_id, **payload)
                        self.wake(None)
                    return view(self, service, session_id)
                if action == "models" and method == "GET":
                    from .core.model_view import view
                    return view(service, session_id)
                if action == "extensions":
                    from .extension_api import dispatch
                    workspace = service.store.require("research_sessions", session_id)["workspace_root"]
                    return dispatch(self, workspace, method, query, payload, command_id)
                if method == "POST":
                    if action == "messages":
                        from .knowledge.human_sources import bind, validate
                        result = service.message(session_id, payload["text"],
                            recipient=payload.get("recipient"), command_id=command_id, sources=payload.get("sources"),
                            source_validator=lambda session, sources: validate(self, session, sources, project_access=project_access))
                        bind(self, service, session_id, result)
                        service.response_to_message(session_id, result["id"],
                                                    command_id="reply:" + result["id"])
                    elif action == "loops":
                        from .loop_compat import start_fields
                        service.start_loop(session_id, command_id=command_id, include_snapshot=False, **start_fields(payload))
                    elif action == "control":
                        operation = payload.pop("action")
                        controls = {"pause": service.pause, "resume": service.resume,
                                    "cancel": service.cancel, "retry": service.retry_step}
                        if operation not in controls:
                            raise ApiError(400, "invalid_request", "Unknown research control")
                        controls[operation](session_id, command_id=command_id, include_snapshot=False, **payload)
                    elif action == "goals":
                        service.revise_goal(session_id, command_id=command_id, include_snapshot=False, **payload)
                    elif action == "budget":
                        from .core.budget import update_budget
                        update_budget(service, session_id, command_id=command_id, include_snapshot=False, **payload)
                    elif action == "models":
                        from .core.models import configure
                        from .core.model_view import applications
                        result = configure(service, session_id, command_id=command_id, **payload)
                        result = {**result, "applications": applications(service, session_id)}
                    elif action == "model-defaults":
                        from .core.model_defaults import apply
                        from .core.model_view import applications
                        result = apply(service, session_id, command_id=command_id, **payload)
                        result = {**result, "applications": applications(service, session_id)}
                    elif action == "spirit":
                        result = service.spirit(session_id, command_id=command_id, **payload)
                    elif action == "branches":
                        result = service.branch(session_id, command_id=command_id, **payload)
                    elif action == "advance":
                        service.advance(session_id, include_snapshot=False)
                    else:
                        raise ApiError(404, "not_found", "No such Session operation")
                    self.wake(session_id)
                    if action in {"loops", "control", "goals", "budget", "advance"}:
                        from .core.execution_control import detail
                        return detail(service, session_view(service, session_id))
                    return result
            if len(parts) == 3 and parts[0] == "decisions" and parts[2] in {"resolve", "withdraw"} and method == "POST":
                if parts[2] == "withdraw":
                    result = service.withdraw_decision(parts[1], reason=payload.get("reason"), command_id=command_id)
                else:
                    result = service.resolve_decision(parts[1], payload.get("answer"),
                                                      answers=payload.get("answers"), command_id=command_id)
                self.wake(result["session_id"])
                return result
            if len(parts) == 3 and parts[0] == "branches" and parts[2] == "merge" and method == "POST":
                result = service.merge_branch(parts[1], command_id=command_id)
                self.wake(result["session_id"])
                return result
        raise ApiError(404, "not_found", "No such research endpoint")


class ResearchHTTPServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, address, application: ResearchApplication, *, maintenance=None):
        from .maintenance import Maintenance
        self.application = application
        self.maintenance = maintenance if maintenance is not None else Maintenance()
        self.maintenance.bind_storage(getattr(application, "data_dir", None))
        super().__init__(address, ResearchHandler)

    def server_close(self):
        self.maintenance.begin_shutdown()
        super().server_close()


class ResearchHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):
        LOG.debug("HTTP " + format, *args)

    def do_GET(self):
        self._dispatch()

    def do_POST(self):
        self._dispatch()

    def do_PUT(self):
        self._dispatch()

    def _dispatch(self):
        path = urlsplit(self.path).path
        control = path == "/_aros/maintenance"
        health = self.command == "GET" and path == "/health"
        read_only = (self.server.maintenance.requested.is_set() and
                     not self.server.maintenance.shutdown_requested.is_set() and
                     self.server.application.maintenance_read(self.command, self.path))
        # Admission includes receiving the body and sending the committed result.
        with self.server.maintenance.operation(allow_draining=control or health or read_only) as admitted:
            if not admitted:
                self.close_connection = True
                self._json(503, {"code": "maintenance", "message": "Research service is draining; retry after restart"})
                return
            self._dispatch_admitted(control, health, read_only)

    def _dispatch_admitted(self, control, health, read_only):
        try:
            if control:
                if not self.server.maintenance.authorized(self.headers.get("Authorization")):
                    self.close_connection = True
                    raise ApiError(401, "unauthorized", "Maintenance requires the launcher control token")
                if self.command != "POST":
                    raise ApiError(405, "method_not_allowed", "Maintenance requires POST")
            body = None
            try:
                raw_body = read_body(self.rfile, self.headers)
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                self.close_connection = True
                return
            if self.command in {"POST", "PUT"}:
                body = json.loads(raw_body) if raw_body else {}
                if not isinstance(body, dict):
                    raise ValueError("Request body must be a JSON object")
            if control:
                if body == {"action": "shutdown"}:
                    result = self.server.maintenance.begin_shutdown()
                elif body == {"action": "quiesce"}:
                    result = self.server.maintenance.begin_quiesce()
                else:
                    raise ApiError(400, "invalid_request", "Maintenance supports action=quiesce or shutdown")
            else:
                from .human_identity import human_request
                from .shared import ProjectAccess
                actor = (self.headers.get("x-aros-actor-user-id") or self.server.application.user_id
                         or self.server.application.personal_user_id)
                with human_request(actor):
                    result = self.server.application.dispatch(self.command, self.path, body,
                        project_access=ProjectAccess.from_headers(self.headers), read_only=read_only)
                if health and self.server.maintenance.requested.is_set():
                    result["status"] = "draining"
            self._json(200, result)
        except BodyError as exc:
            self.close_connection = True
            self._json(exc.status, {"code": "invalid_request", "message": str(exc)})
        except ApiError as exc:
            self._json(exc.status, {"code": exc.code, "message": str(exc)})
        except HarnessError as exc:
            self._json(exc.status, exc.error)
        except (Conflict, NotReady) as exc:
            self._json(409, {"code": "conflict", "message": str(exc)})
        except UniverseError as exc:
            status = {"not_found": 404, "invalid_request": 400, "conflict": 409,
                      "unavailable": 503, "timeout": 503}.get(exc.code, 500)
            details = getattr(exc, "details", None)
            self._json(status, {"code": exc.code, "message": str(exc), **({"details": details} if details else {})})
        except KeyError as exc:
            self._json(404, {"code": "not_found", "message": str(exc)})
        except (ValueError, TypeError) as exc:
            self._json(400, {"code": "invalid_request", "message": str(exc)})
        except Exception:
            LOG.exception("Research request failed")
            self._json(500, {"code": "research_error", "message": "Research operation failed; see the service log"})

    def _json(self, status, value):
        from .loop_compat import public_aliases
        value = public_aliases(value)
        data = json.dumps(value, ensure_ascii=False).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            if self.server.maintenance.requested.is_set():
                self.close_connection = True
            if self.close_connection:
                self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            self.close_connection = True
