"""Product access to subresearch, published materials and scoped Dreaming."""
from __future__ import annotations

from functools import lru_cache
from contextlib import contextmanager

from .api import ApiError
from .universe_adapter import DreamingPublisher


@lru_cache(maxsize=1)
def summary_counter():
    try:
        import tiktoken
    except ImportError:
        return None
    encoding = tiktoken.get_encoding("o200k_base")
    return lambda text: len(encoding.encode(text, disallowed_special=()))


class SupportAPI:
    def __init__(self, application, *, exact_scope=False):
        self.app = application
        self.exact_scope = exact_scope

    def universe(self, scope=None):
        from .knowledge import UniverseClient
        if not self.app.universe_executable:
            raise ApiError(503, "not_configured", "Configure the Universe executable for material and memory operations")
        return UniverseClient(self.app.data_dir / "universe", executable=self.app.universe_executable,
                              scope=scope, storage=self.app.storage, exact_scope=self.exact_scope)

    def dreaming(self, scope=None):
        from .dreaming import DreamingService
        from .dreaming.files import DreamingFiles
        universe = self.universe(scope)
        state = self.app.db_target("dreaming")
        return DreamingService(state, self.app.gateway,
            DreamingPublisher(universe), token_counter=summary_counter(),
            file_publisher=DreamingFiles(universe, self.app.gateway, state, self.app.db_target("knowledge"),
                                        project_title=self._dreaming_project_title))

    def _dreaming_project_title(self, scope):
        with self.app.service() as research:
            try:
                project = research.organization.project(scope["project_id"])
            except KeyError:
                return "Project"
            if any(project[key] != scope[key] for key in ("user_id", "workspace_id")):
                raise KeyError(scope["project_id"])
            return project["title"]

    def ttcs(self):
        from .ttcs import TTCSService
        return TTCSService(self.app.db_target("ttcs"), self.app.gateway, on_run_prepared=self.register_run,
                           on_run_observed=self.recover_run, model_update=self.ttcs_model_update)

    def ttcs_model_update(self, task_id, actor):
        from .core.models import delegated_selection
        with self.app.service() as research:
            return delegated_selection(research, "ttcs", task_id, actor)

    def support_profile(self, spec):
        from .tools import ResearchTools
        from .knowledge.delegation import worker_tools
        tools = ResearchTools._child_tools({**spec, "tools": spec.get("tools") or self.app.default_tools()})
        tools = worker_tools(tools)
        return {"tools": tools, "external_tools": [tool["name"] for tool in tools
                if tool["name"] in {"knowledge", "read_source", "extensions", "ttcs"}]}

    def run_tools(self, snapshot, actor):
        from .external_tools import ExternalTools
        from .support_tool_errors import tool_failures
        with self.app.service() as research:
            if snapshot["spec"]["domain"].get("session_id"):
                research.observe_related_run(snapshot, actor=actor)
            ExternalTools(self.app.gateway, self.app.tool_handlers(research), state_path=research.db.target).advance(snapshot,
                observations=tool_failures(self.app.data_dir, self.app.storage, snapshot, actor))

    def knowledge(self, scope=None):
        from .knowledge import KnowledgeService
        return KnowledgeService(self.universe(scope), state_path=self.app.db_target("knowledge"),
            gateway=self.app.gateway, on_run_prepared=self.register_run, on_run_observed=self.recover_run,
            on_run_state=self.recover_run_state,
            on_run_tools=self.run_tools, tool_catalog=self.support_profile,
            model_preparation=self.knowledge_model_preparation, on_reading_prepared=self.register_knowledge_reading)

    def register_knowledge_reading(self, spec, cursor):
        from .core.models import register_deferred
        with self.app.service() as research:
            register_deferred(research, spec, cursor)

    @contextmanager
    def knowledge_model_preparation(self, spec, cursor):
        from .core.models import deferred_preparation
        with self.app.service() as research, deferred_preparation(research, spec, cursor) as selection:
            yield selection

    def recover_run_state(self, state, actor):
        from .auxiliary_recovery import ACTORS, at_capacity
        session_id = (state.get("domain") or {}).get("session_id")
        if not session_id or actor not in ACTORS:
            return False
        if at_capacity(state):
            from .context_recovery import ContextRecovery
            with self.app.service() as research:
                ContextRecovery(self.app, research).automatic(session_id, run_id=state["run_id"])
        return True

    def recover_run(self, snapshot, actor):
        from .auxiliary_recovery import ACTORS, AuxiliaryRecovery, at_capacity, continuation_for
        if actor not in ACTORS:
            return None
        session_id = snapshot["spec"]["domain"].get("session_id")
        if session_id:
            from .context_recovery import ContextRecovery
            with self.app.service() as research:
                research.observe_related_run(snapshot, actor=actor)
                from .support_results import report_repetition
                report_repetition(self.app, research, snapshot, actor)
                if not at_capacity(snapshot):
                    return None
                return ContextRecovery(self.app, research).automatic(session_id, run_id=snapshot["spec"]["run_id"])
        if not at_capacity(snapshot) and not self.app.has_domain("continuation"):
            return None
        if not self.app.universe_executable:
            return {"recovery_status": "not_configured", "error": "Context recovery requires Universe publication"}
        return AuxiliaryRecovery(continuation_for(self.app)).advance(snapshot, actor)

    def register_run(self, spec, actor):
        if spec["domain"].get("session_id"):
            from .core.dispatch import register_related_run
            with self.app.service() as research:
                register_related_run(research, spec, actor)

    def dispatch(self, method, parts, query, payload, command_id):
        if method == "POST" and parts == ["ttcs"]:
            from .loop_work import admit, coordinate
            session_id = (payload.get("parent") or {}).get("session_id")
            if not session_id:
                raise ValueError("Scaling needs its owning research Session")
            with self.app.service() as research, coordinate(research, session_id):
                session = research.store.require("research_sessions", session_id)
                admit(research, session_id, session["current_loop"])
                return self._dispatch(method, parts, query, payload, command_id)
        return self._dispatch(method, parts, query, payload, command_id)

    def _dispatch(self, method, parts, query, payload, command_id):
        if parts[0] == "ttcs":
            service = self.ttcs()
            if parts == ["ttcs"] and method == "GET":
                scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                return service.list(scope=scope, session_id=query.get("session_id", [None])[0],
                    before=int(query["before"][0]) if "before" in query else None,
                    limit=int(query.get("limit", ["50"])[0]))
            if parts == ["ttcs"] and method == "POST":
                from .ttcs import BranchSpec
                from .tools import ResearchTools
                from .workspace_layout import support_directory
                from .support_results import register
                task_id = payload.pop("task_id")
                parent = payload.get("parent") or {}
                session_id = parent.get("session_id")
                if not session_id:
                    raise ValueError("Scaling needs its owning research Session")
                with self.app.service() as research:
                    import json
                    session = research.store.require("research_sessions", session_id)
                    if payload["scope"] != json.loads(session["scope"]):
                        raise ValueError("Scaling must use its owning Session's scope")
                    directory = support_directory(session_id, "scaling", session_root=session["session_directory"])
                    payload["workspace_root"] = session["workspace_root"]
                    payload["working_directory"] = session["working_directory"]
                    payload["execution_target"] = service.submission_target(task_id, json.loads(session["execution_target"]))
                    payload["parent"] = {"session_id": session_id, "loop_id": session["current_loop"]}
                payload["scaling_directory"] = directory
                payload["write_scope"] = {"roots": [directory]}

                def branch_spec(branch):
                    tools = ResearchTools._child_tools({**branch, "write_scope": payload["write_scope"]}, scaling=True)
                    names = {tool["name"] for tool in tools}
                    return BranchSpec(**{**branch, "tools": tools,
                        "external_tools": [name for name in branch.get("external_tools", []) if name in names]})

                payload["branches"] = [branch_spec(branch) for branch in payload["branches"]]
                if payload.get("integrator"):
                    payload["integrator"] = branch_spec(payload["integrator"])
                result = service.submit(task_id, **payload)
                with self.app.service() as research:
                    from .loop_work import check
                    check(research, session_id)
                    register(research, "ttcs", task_id, session_id=session_id,
                             loop_id=payload["parent"]["loop_id"])
                self.app.wake(session_id)
                return result
            if len(parts) == 2 and method == "GET":
                return service.get(parts[1])
            if len(parts) == 4 and parts[2] == "sources" and method == "GET":
                return service.source(parts[1], parts[3], block=int(query.get("block", ["0"])[0]),
                    offset=int(query.get("offset", ["0"])[0]), limit=int(query.get("limit", ["65536"])[0]),
                    original=query.get("original", ["false"])[0].lower() == "true")
            if len(parts) == 5 and parts[2] == "runs" and parts[4] == "read" and method == "GET":
                identity = service.identity(parts[1])
                selectors = {**identity["scope"], "session_id": identity["parent"].get("session_id")}
                if any(key in query and query[key] != [selectors.get(key)]
                       for key in ("user_id", "workspace_id", "project_id", "session_id")):
                    raise KeyError(parts[1])
                return service.read_run(parts[1], parts[3], record=query.get("record", ["snapshot"])[0],
                    revision=int(query["revision"][0]) if "revision" in query else None,
                    event_cursor=int(query["event_cursor"][0]) if "event_cursor" in query else None,
                    pointer=query.get("pointer", [None])[0], offset=int(query.get("offset", ["0"])[0]),
                    limit=int(query.get("limit", ["16384"])[0]))
            if len(parts) == 3 and method == "POST":
                if parts[2] == "continue":
                    from .scaling_access import continue_task
                    return continue_task(self.app, service, parts[1], payload, command_id)
                if parts[2] == "collect":
                    from .support_results import publish_ttcs
                    result = service.collect(parts[1], **payload)
                    with self.app.service() as research:
                        publish_ttcs(research, service.collect(parts[1], "research-support"))
                    return result
                if parts[2] == "input":
                    return service.input(parts[1], payload.pop("message"), command_id, **payload)
                if parts[2] == "control":
                    return service.control(parts[1], payload.pop("action"), command_id, **payload)
        if parts[0] == "dreaming":
            if parts == ["dreaming", "tools"] and method == "GET":
                return {"tools": self.support_profile({})["tools"]}
            service = self.dreaming(payload.get("scope"))
            if parts in (["dreaming", "plans"], ["dreaming", "mind"]) and method == "GET":
                scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                return service.plan(scope) if parts[1] == "plans" else service.mind(scope)
            if parts == ["dreaming", "plans"] and method == "POST":
                scope = payload.pop("scope")
                payload["workspace_root"] = self.app.gateway.capabilities()["workspace_root"]
                if (payload.get("enabled") and "tools" not in payload
                        and "tools" not in service.automatic_config(scope)["config"]):
                    payload.update(self.support_profile({}))
                result = service.configure_auto(scope, **payload)
                self.app.wake(None)
                return result
            if parts == ["dreaming"] and method == "GET":
                scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                return service.list(scope=scope, limit=int(query.get("limit", ["50"])[0]),
                    before=int(query["before"][0]) if "before" in query else None,
                    status=query.get("status", [None])[0])
            if parts == ["dreaming"] and method == "POST":
                from .dreaming import SourceCut
                job_id = payload.pop("job_id")
                payload["source_cuts"] = [SourceCut(**cut) for cut in payload["source_cuts"]]
                if "tools" not in payload:
                    payload.update(self.support_profile({}))
                return service.submit(job_id, **payload)
            if parts == ["dreaming", "context"] and method == "POST":
                return service.context(**payload, exact_scope=self.exact_scope)
            if len(parts) == 2 and method == "GET":
                return service.get(parts[1])
            if len(parts) == 3 and method == "POST":
                if parts[2] == "repair":
                    from .human_identity import current_user_id
                    result = service.repair(parts[1], command_id=command_id,
                        expected_draft_revision=payload["expected_draft_revision"],
                        feedback=payload.get("feedback", ""), author=current_user_id() or "human")
                    self.app.wake(None)
                    return result
                if parts[2] == "refine":
                    from .human_identity import current_user_id
                    return service.refine(parts[1], feedback=payload["feedback"], command_id=command_id,
                                          author=current_user_id() or "human")
                if parts[2] == "draft":
                    return service.set_draft(parts[1], author="human", **payload)
                if parts[2] == "publish":
                    return service.publish(parts[1])
                if parts[2] == "input":
                    return service.input(parts[1], payload["message"], command_id)
                if parts[2] == "control":
                    return service.control(parts[1], payload["action"], command_id)
        if parts[0] == "universe" and len(parts) == 2 and method == "POST":
            from .knowledge import KnowledgeService
            scope = payload.pop("scope")
            universe = self.universe(scope)
            service = KnowledgeService(universe, state_path=self.app.db_target("knowledge"), gateway=self.app.gateway)
            try:
                if parts[1] == "find":
                    return service.find(scope=scope, **payload)
                if parts[1] == "read":
                    from .knowledge.activity_access import read_for_human
                    return read_for_human(self.app, service, scope, payload, command_id)
                if parts[1] == "history":
                    page = universe.history(**payload)
                    return service.annotate_files(page)
                if parts[1] == "related":
                    return universe.related(**payload)
            finally:
                service.close()
        if parts == ["knowledge", "materials"] and method == "POST":
            from .knowledge import KnowledgeService
            from .knowledge_access import material_workspace, source_path, interpretation_spec
            scope = payload.pop("scope")
            session_id = payload.pop("session_id", None)
            root, directory = material_workspace(self.app, scope,
                session_id=session_id, working_directory=payload.pop("working_directory", None))
            path = source_path(payload.pop("path"), root, directory, gateway=self.app.gateway)
            service = KnowledgeService(self.universe(scope), state_path=self.app.db_target("knowledge"), workspace_root=root)
            try:
                payload["interpretation_spec"] = interpretation_spec(self.app, scope, session_id, command_id)
                result = service.ingest(path, scope=scope, operation_id=command_id, **payload)
                self.app.wake(None)
                return result
            finally:
                service.close()
        if parts[0] == "knowledge":
            if parts == ["knowledge", "bibliography", "styles"] and method == "GET":
                from .knowledge.citations import styles
                return styles(self.universe())
            from .knowledge import KnowledgeService
            from .knowledge_access import bind_sources, material_workspace
            scope = payload.pop("scope", None) or {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
            service = self.knowledge(scope)
            try:
                if parts == ["knowledge", "embeddings"]:
                    from .knowledge.semantic import KnowledgeSemantic
                    owner = KnowledgeSemantic(service)
                    if method == "GET":
                        result = owner.get(scope)
                        if self.exact_scope and result.get("configuration"):
                            result["configuration"].pop("credential_ref", None)
                        return result
                    if method == "POST":
                        result = owner.configure(scope=scope, command_id=command_id, **payload)
                        self.app.wake(None)
                        return result
                from .knowledge_ecosystem_api import SECTIONS, dispatch as ecosystem_request
                if len(parts) >= 2 and parts[1] in SECTIONS:
                    return ecosystem_request(service, method, parts, query, payload, command_id, scope, application=self.app)
                from .knowledge_library_api import SECTIONS as CONTENT_SECTIONS, dispatch as content_request
                if len(parts) >= 2 and parts[1] in CONTENT_SECTIONS:
                    return content_request(service, method, parts, payload, command_id, scope, application=self.app)
                if parts == ["knowledge", "documents", "read"] and method == "POST":
                    return service.documents().read(scope=scope, **payload)
                if parts == ["knowledge", "documents", "save"] and method == "POST":
                    return service.documents().save(scope=scope, command_id=command_id, **payload)
                if parts == ["knowledge", "collections", "entries"] and method == "POST":
                    from .knowledge.activity_access import entries_for_human
                    return entries_for_human(self.app, service, scope, payload)
                from .knowledge_task_api import handles, dispatch as task_request
                if handles(service, method, parts, query, scope):
                    if method == "POST" and parts[-1] == "continue":
                        from .loop_work import coordinate
                        from .support_parent import admit_continuation
                        tasks = service.tasks()
                        session_id = tasks.session_for(parts[2], scope=scope)
                        if session_id:
                            with self.app.service() as research, coordinate(research, session_id):
                                task = tasks.get(parts[2], scope=scope, session_id=session_id)
                                if not tasks.has_continuation(parts[2], command_id, scope=scope, session_id=session_id):
                                    admit_continuation(self.app, research, "knowledge", parts[2], session_id, task["loop_id"])
                                result = task_request(service, method, parts, query, payload, command_id, scope)
                        else:
                            result = task_request(service, method, parts, query, payload, command_id, scope)
                    else:
                        result = task_request(service, method, parts, query, payload, command_id, scope, application=self.app)
                    if method == "POST":
                        self.app.wake(None)
                    return result
                from .knowledge_user_api import ROUTES, dispatch
                if len(parts) >= 2 and parts[1] in ROUTES:
                    return dispatch(self.app, service, method, parts, query, payload, command_id, scope)
                if parts == ["knowledge", "map"] and method == "GET":
                    import json
                    from .knowledge.maps import read, render
                    from .knowledge._storage import visible_scope
                    session_id = query.get("session_id", [None])[0]
                    if session_id:
                        with self.app.service() as research:
                            session = research.store.require("research_sessions", session_id)
                            if not visible_scope(json.loads(session["scope"]), scope, exact_scope=self.exact_scope):
                                raise KeyError(session_id)
                            service.workspace_root = session["workspace_root"]
                    else:
                        service._workspace_root()
                    page = read(service, scope=scope, session_id=session_id,
                                cursor=query.get("cursor", [None])[0], limit=int(query.get("limit", ["20"])[0]))
                    return {**page, "markdown": render(page)}
                if parts == ["knowledge", "coverage"]:
                    if method == "GET":
                        return service.list_coverage(scope=scope,
                            before=int(query["before"][0]) if "before" in query else None,
                            limit=int(query.get("limit", ["50"])[0]))
                    if method == "POST":
                        return service.prepare_coverage(scope=scope, operation_id=command_id, **payload)
                if len(parts) == 3 and parts[1] == "coverage" and method == "GET":
                    return service.get_coverage(parts[2], scope=scope)
                if len(parts) == 4 and parts[1] == "coverage" and method == "POST":
                    if parts[3] == "revise":
                        return service.revise_coverage(parts[2], scope=scope, command_id=command_id, **payload)
                    if parts[3] == "search":
                        result = service.prepare_gap_search(parts[2], scope=scope,
                                                            search_operation_id=command_id, **payload)
                        self.app.wake(None)
                        return result
                if parts == ["knowledge", "overviews"] and method == "POST":
                    from .knowledge_access import prepare_overview
                    result = prepare_overview(self.app, service, scope, payload, command_id)
                    self.app.wake(None)
                    return result
                if len(parts) == 3 and parts[1] == "overviews" and method == "GET":
                    return service.get_overview(parts[2], scope=scope)
                if parts == ["knowledge", "syntheses"] and method == "POST":
                    from .knowledge_access import prepare_synthesis
                    result = prepare_synthesis(self.app, service, scope, payload, command_id)
                    self.app.wake(None)
                    return result
                if parts == ["knowledge", "syntheses"] and method == "GET":
                    return service.list_syntheses(scope=scope,
                        before=int(query["before"][0]) if "before" in query else None,
                        limit=int(query.get("limit", ["50"])[0]))
                if len(parts) == 3 and parts[1] == "syntheses" and method == "GET":
                    return service.get_synthesis(parts[2], scope=scope)
                if parts == ["knowledge", "providers"] and method == "GET":
                    return {"items": [provider.description() for provider in service.search_providers]}
                if parts == ["knowledge", "searches"] and method == "GET":
                    return service.list_searches(scope=scope, before=int(query["before"][0]) if "before" in query else None,
                                                 limit=int(query.get("limit", ["50"])[0]))
                if parts == ["knowledge", "searches"] and method == "POST":
                    result = service.prepare_search(scope=scope, operation_id=command_id, **payload)
                    self.app.wake(None)
                    return result
                if len(parts) == 3 and parts[1] == "searches" and method == "GET":
                    return service.get_search(parts[2], scope=scope)
                if parts == ["knowledge", "acquisitions"] and method == "GET":
                    return service.list_acquisitions(scope=scope, before=int(query["before"][0]) if "before" in query else None,
                                                     limit=int(query.get("limit", ["50"])[0]))
                if parts == ["knowledge", "acquisitions"] and method == "POST":
                    from .knowledge_access import interpretation_spec
                    root, directory = material_workspace(self.app, scope,
                        session_id=payload.get("session_id"), working_directory=payload.get("working_directory"))
                    sources = bind_sources(payload["sources"], root, directory, gateway=self.app.gateway)
                    result = service.prepare_acquisition(sources, scope=scope, operation_id=command_id,
                        interpretation_spec=interpretation_spec(self.app, scope, payload.get("session_id"), command_id))
                    self.app.wake(None)
                    return result
                if len(parts) == 3 and parts[1] == "acquisitions" and method == "GET":
                    return service.get_acquisition(parts[2], scope=scope)
                if len(parts) == 4 and parts[1] == "acquisitions" and parts[3] == "items" and method == "GET":
                    return service.acquisition_items(parts[2], scope=scope,
                        after=int(query.get("after", ["-1"])[0]), limit=int(query.get("limit", ["50"])[0]))
                if len(parts) == 4 and parts[1] == "acquisitions" and parts[3] in {"pause", "cancel", "resume"} and method == "POST":
                    if payload:
                        raise ValueError("Controls retain the saved acquisition request")
                    result = service.control_acquisition(parts[2], parts[3], scope=scope, command_id=command_id)
                    self.app.wake(None)
                    return result
                if parts == ["knowledge", "changes"] and method == "GET":
                    return service.acquisition_changes(scope=scope, after=int(query.get("after", ["0"])[0]), limit=int(query.get("limit", ["50"])[0]))
                if parts == ["knowledge", "query"] and method == "POST":
                    return service.query(scope=scope, **payload)
            finally:
                service.close()
        raise ApiError(404, "not_found", "No such research support endpoint")
