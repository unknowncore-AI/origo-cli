"""Material ingestion and durable submission/result collection for Knowledge research."""
from __future__ import annotations

from contextlib import contextmanager
from copy import deepcopy
import hashlib
import json

from aros_research.loop_compat import metadata
from pathlib import Path
from typing import TYPE_CHECKING, Any, Iterable, Mapping

from ..client import HarnessError
from ..database import connect, local_path, migrate
from ..harness import RunGateway
from ..storage.heads import HEADS
from .client import UniverseClient, UniverseConflict
from .download import AcquisitionLimits

if TYPE_CHECKING:
    from aros_protocol import RunSnapshot, RunSpec


def _json(value: Any) -> str:
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


class KnowledgeService:
    def __init__(self, universe: UniverseClient, *, state_path: str | Path, gateway: RunGateway | None = None,
                 acquisition_limits: AcquisitionLimits | None = None, search_providers=None, ocr_config=None,
                 on_run_prepared=None, on_run_observed=None, on_run_tools=None, tool_catalog=None, workspace_root=None,
                 model_preparation=None, on_reading_prepared=None, on_run_state=None):
        self.universe = universe
        self.exact_scope = getattr(universe, "exact_scope", False)
        self.gateway = gateway
        self.on_run_prepared = on_run_prepared
        self.on_run_observed = on_run_observed
        self.on_run_state = on_run_state
        self.on_run_tools = on_run_tools
        self.tool_catalog = tool_catalog
        self.model_preparation = model_preparation
        self.on_reading_prepared = on_reading_prepared
        self.state_path = state_path
        self.acquisition_limits = acquisition_limits
        self.ocr_config = ocr_config
        self._acquisition_service = None
        self.workspace_root = workspace_root
        if search_providers is None:
            from .configuration import search_configuration
            search_providers = search_configuration(local_path(state_path).parent)
        self.search_providers = tuple(search_providers)
        self._search_service = None
        self.db = connect(state_path)
        try:
            migrate(self.db, HEADS["knowledge"])
        except BaseException:
            self.db.close()
            raise

    def close(self) -> None:
        self.db.close()

    def user_configuration(self):
        from .user_config import UserKnowledgeConfig
        return UserKnowledgeConfig(self)

    def user_tasks(self):
        from .user_tasks import UserKnowledgeTasks
        return UserKnowledgeTasks(self)

    def tasks(self):
        from .tasks import KnowledgeTasks
        return KnowledgeTasks(self)

    def documents(self, *, reference_scope=None):
        from .documents import KnowledgeDocuments
        return KnowledgeDocuments(self, reference_scope=reference_scope)

    def trace(self):
        from .trace import KnowledgeTrace
        return KnowledgeTrace(self)

    def acquisition_limits_for(self, scope, *, operation_id=None):
        """Freeze new admissions from the workspace's current capture choices."""
        if self.acquisition_limits is not None:
            return self.acquisition_limits
        from ._storage import identity, json_text, normalize_scope
        if operation_id is not None:
            saved = self.db.execute(f"""SELECT {json_text(self.db.dialect, 'request_json', 'limits')} AS limits
                FROM knowledge_acquisitions WHERE key=:key""",
                {"key": identity([normalize_scope(scope), operation_id])}).fetchone()
            if saved is not None:
                return AcquisitionLimits(**json.loads(saved["limits"]))
        choices = self.user_configuration().get(scope, include_usage=False)["acquisition"]
        return AcquisitionLimits(max_bytes=choices["max_bytes"], timeout=choices["transfer_timeout"],
                                 network_timeout=choices["network_timeout"])

    def _acquirer(self, scope=None, *, operation_id=None):
        if scope is not None:
            from .acquisition import AcquisitionService
            return AcquisitionService(self.universe, self.state_path, self.acquisition_limits_for(scope, operation_id=operation_id),
                                      self.ocr_config, workspace_root=self._workspace_root(), gateway=self.gateway)
        if self._acquisition_service is None:
            from .acquisition import AcquisitionService
            self._acquisition_service = AcquisitionService(self.universe, self.state_path, self.acquisition_limits, self.ocr_config,
                                                           workspace_root=self._workspace_root(), gateway=self.gateway)
        return self._acquisition_service

    def _workspace_root(self):
        if self.workspace_root is None and callable(getattr(self.gateway, "capabilities", None)):
            self.workspace_root = self.gateway.capabilities()["workspace_root"]
        return self.workspace_root

    def _files(self):
        from .files import MaterialFiles
        root = self._workspace_root()
        return MaterialFiles(self.universe, self.state_path, root) if root is not None else None

    def annotate_files(self, page):
        files = self._files()
        if files:
            page = {**page, "items": files.annotate_many(page["items"])}
            from .synthesis_view import annotate
            page = annotate(page, files)
        return page

    def acquire(self, sources, *, scope, operation_id, max_workers=4, interpretation_spec=None,
                interpretation_required=True):
        """Finish one acquisition request; independent sources overlap internally.

        Retry the same operation to recover publication interruptions. New
        operation IDs revalidate URLs and process only changed content/parsers.
        Local paths must be resolved/authorized by the owning workspace adapter.
        Agent retrieval passes interpretation_required=False; explicit imports
        retain the normal semantic-reading handoff.
        """
        from .automatic import annotate, prepare
        result = self._acquirer(scope, operation_id=operation_id).acquire(sources, scope=scope, operation_id=operation_id, max_workers=max_workers,
                                        interpretation_spec=interpretation_spec,
                                        interpretation_required=interpretation_required)
        prepare(self, result)
        return annotate(self, result)

    def prepare_acquisition(self, sources, *, scope, operation_id, interpretation_spec=None,
                            interpretation_required=True, result_limit=None):
        """Persist one request without fetching, parsing, publishing or waiting on I/O."""
        from .automatic import annotate
        result = self._acquirer(scope, operation_id=operation_id).prepare(sources, scope=scope, operation_id=operation_id,
                                         interpretation_spec=interpretation_spec,
                                         interpretation_required=interpretation_required, result_limit=result_limit)
        return annotate(self, result)

    def pending_acquisitions(self):
        """Internal worker enumeration across this database's known scopes."""
        return self._acquirer().pending_acquisitions()

    def get_acquisition(self, operation_id, *, scope):
        from .automatic import annotate
        return annotate(self, self._acquirer().get(operation_id, scope=scope))

    def poll_acquisition(self, operation_id, *, scope):
        from ._storage import identity, normalize_scope
        key = identity([normalize_scope(scope), operation_id])
        row = self.db.execute("""SELECT result_json,workspace_root,files_ready,control_state
            FROM knowledge_acquisitions WHERE key=:key""", {"key": key}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        if row["control_state"] == "active" and row["result_json"] is None:
            updates = self.db.execute("""SELECT result_json FROM knowledge_acquisition_items
                WHERE task_key=:key AND done=0 AND result_json IS NOT NULL""", {"key": key}).fetchall()
            if not any(json.loads(item["result_json"])["status"] == "retryable_error" for item in updates):
                if updates or self.db.execute("""SELECT 1 FROM knowledge_acquisition_items
                        WHERE task_key=:key AND done=0 LIMIT 1""", {"key": key}).fetchone():
                    return None
                if row["workspace_root"] and not row["files_ready"]:
                    return None
        return self.get_acquisition(operation_id, scope=scope)

    def list_acquisitions(self, *, scope, before=None, limit=50):
        return self._acquirer().list(scope=scope, before=before, limit=limit)

    def resume_acquisition(self, operation_id, *, scope, max_workers=4, item_limit=None, result_limit=None):
        from .user_controls import flush_acquisition
        flush_acquisition(self, operation_id, scope)
        from .automatic import annotate, prepare
        result = self._acquirer().resume(operation_id, scope=scope, max_workers=max_workers,
                                        item_limit=item_limit, result_limit=result_limit)
        prepare(self, result)
        return annotate(self, result)

    def advance_acquisition_item(self, operation_id, ordinal, *, scope):
        from .user_controls import flush_acquisition
        flush_acquisition(self, operation_id, scope)
        from .automatic import prepare
        result = self._acquirer().advance_item(operation_id, ordinal, scope=scope)
        prepare(self, result)
        return result

    def acquisition_items(self, operation_id, *, scope, after=-1, limit=50, completed_only=False):
        from .automatic import annotate
        return annotate(self, self._acquirer().items(operation_id, scope=scope,
            after=after, limit=limit, completed_only=completed_only))

    def control_acquisition(self, operation_id, action, *, scope, command_id):
        from .user_controls import control_acquisition
        return control_acquisition(self, operation_id, action, scope=scope, command_id=command_id)

    def pending_acquisition_ids(self, *, scope):
        return self._acquirer().pending(scope=scope)

    def acquisition_changes(self, *, scope, after=0, limit=50):
        return self._acquirer().changes(scope=scope, after=after, limit=limit)

    def query(self, query="", *, scope, cursor=None, limit=20, syntax="literal", include_history=False,
              request_context=None, category=None, include_content=True, kind=None, mode="auto", library_filter=None):
        from .discovery import query as discover
        return discover(self, query, scope=scope, cursor=cursor, limit=limit, syntax=syntax,
            include_history=include_history, request_context=request_context, category=category,
            include_content=include_content, kind=kind, mode=mode, library_filter=library_filter)

    def _overviews(self):
        from .overview import OverviewService
        return OverviewService(self)

    def prepare_overview(self, material_ref, representation_ref, *, scope, operation_id, spec,
                         request_context=None, detail="overview", parent_acquisition_key=None, model_event_cursor=None):
        """Persist selected-material interpretation; spec is bound by the owning Session, not HTTP input."""
        return self._overviews().prepare(material_ref, representation_ref, scope=scope, operation_id=operation_id,
                                        spec=spec, request_context=request_context, detail=detail,
                                        parent_acquisition_key=parent_acquisition_key, model_event_cursor=model_event_cursor)

    def get_overview(self, operation_id, *, scope):
        return self._overviews().get(operation_id, scope=scope)

    def pending_overviews(self):
        return self._overviews().pending()

    def resume_overview(self, operation_id, *, scope):
        """Advance bounded reading work through submit/collect, never a provider loop."""
        return self._overviews().resume(operation_id, scope=scope)

    def annotate_overviews(self, page, *, scope, request_context=None):
        """Attach saved reading views without requiring a model interpretation."""
        from .representations import annotate
        return annotate(self, self._overviews().annotate(page, scope=scope, request_context=request_context), scope=scope)

    def _syntheses(self):
        from .synthesis import SynthesisService
        return SynthesisService(self)

    def prepare_synthesis(self, materials, *, question, scope, operation_id, spec,
                          request_context=None, previous_ref=None, model_event_cursor=None):
        return self._syntheses().prepare(materials, question=question, scope=scope, operation_id=operation_id,
            spec=spec, request_context=request_context, previous_ref=previous_ref, model_event_cursor=model_event_cursor)

    def get_synthesis(self, operation_id, *, scope):
        return self._syntheses().get(operation_id, scope=scope)

    def list_syntheses(self, *, scope, before=None, limit=50):
        return self._syntheses().list(scope=scope, before=before, limit=limit)

    def pending_syntheses(self):
        return self._syntheses().pending()

    def resume_synthesis(self, operation_id, *, scope):
        return self._syntheses().resume(operation_id, scope=scope)

    def find(self, query="", *, scope, kind=None, cursor=None, limit=20, request_context=None, category=None,
             current_sources_only=False, exact_scope=False, library_filter=None):
        options = {"category": category} if category is not None else {}
        if current_sources_only:
            options["current_sources_only"] = True
        if exact_scope:
            options["exact_scope"] = True
        if library_filter is not None:
            options["library_filter"] = library_filter
        page = self.universe.find(query, scope=scope, kind=kind, cursor=cursor, limit=limit, **options)
        page = self.annotate_files(page)
        return self.annotate_overviews(page, scope=scope, request_context=request_context)

    def read_source(self, ref, *, scope, offset=0, limit=65536, pointer=None):
        """Read an exact original/representation/part version using byte cursors."""
        if pointer is None:
            page = self.universe.read(ref, scope=scope, offset=offset, limit=limit)
        else:
            from .structured import read
            page = read(self.universe, ref, scope=scope, pointer=pointer, offset=offset, limit=limit)
        objects = self.annotate_files({"items": [page["object"]]})
        page["object"] = self.annotate_overviews(objects, scope=scope)["items"][0]
        return page

    def collection_entries(self, ref, *, scope, path="", cursor=None, limit=50):
        """Read one directory of an exact retained collection; no member I/O."""
        from .collections import entries
        return entries(self.universe, ref, scope=scope, cache_root=self._collection_cache_root(),
                       path=path, cursor=cursor, limit=limit)

    def _collection_scan(self, ref, *, scope, cursor=None, limit=50):
        from .collections import scan
        return scan(self.universe, ref, scope=scope, cache_root=self._collection_cache_root(), cursor=cursor, limit=limit)

    def _collection_cache_root(self):
        root = self._workspace_root()
        return (Path(root) / "System" if root is not None else local_path(self.state_path).parent) / "cache" / "knowledge-collections"

    def _searcher(self):
        if self._search_service is None:
            from .search import SearchService
            self._search_service = SearchService(self.state_path, self.search_providers, exact_scope=self.exact_scope,
                                                 gateway=self.gateway)
        return self._search_service

    def prepare_search(self, query=None, *, queries=None, scope, operation_id, providers=None, limit=5):
        return self._searcher().prepare(query, queries=queries, scope=scope, operation_id=operation_id, providers=providers, limit=limit)

    def search(self, query=None, *, queries=None, scope, operation_id, providers=None, limit=5):
        """Actual network discovery; query() remains local lexical retrieval."""
        return self._searcher().search(query, queries=queries, scope=scope, operation_id=operation_id, providers=providers, limit=limit)

    def get_search(self, operation_id, *, scope):
        return self._searcher().get(operation_id, scope=scope)

    def list_searches(self, *, scope, before=None, limit=50):
        return self._searcher().list(scope=scope, before=before, limit=limit)

    def resume_search(self, operation_id, *, scope):
        return self._searcher().resume(operation_id, scope=scope)

    def pending_searches(self):
        return self._searcher().pending()

    def _coverage(self):
        from .coverage import CoverageService
        return CoverageService(self)

    def prepare_coverage(self, question, *, scope, operation_id, requirements=None, task_id=None):
        return self._coverage().prepare(question, scope=scope, operation_id=operation_id,
                                        requirements=requirements, task_id=task_id)

    def get_coverage(self, operation_id, *, scope):
        return self._coverage().get(operation_id, scope=scope)

    def list_coverage(self, *, scope, before=None, limit=50, exact_scope=False):
        return self._coverage().list(scope=scope, before=before, limit=limit,
                                     exact_scope=exact_scope or self.exact_scope)

    def revise_coverage(self, operation_id, *, scope, expected_revision, command_id,
                        requirements=None, assessments=None):
        return self._coverage().revise(operation_id, scope=scope, expected_revision=expected_revision,
                                       command_id=command_id, requirements=requirements, assessments=assessments)

    def prepare_gap_search(self, operation_id, requirement_ids, query, *, scope, search_operation_id,
                           providers=None, limit=5):
        return self._coverage().prepare_search(operation_id, requirement_ids, query, scope=scope,
            search_operation_id=search_operation_id, providers=providers, limit=limit)

    @contextmanager
    def _transaction(self, task_id, *, owners=()):
        with self.db.transaction(write=True, owner=("knowledge-task", task_id), owners=owners):
            yield

    def ingest(
        self, path: str | Path, *, scope: Mapping[str, str], operation_id: str,
        title: str | None = None, kind: str = "material", object_id: str | None = None,
        base_version: str | None = None, sources: Iterable[Mapping[str, Any]] = (),
        metadata: Mapping[str, Any] | None = None, text_representation: str | None = None,
        interpretation_spec=None, interpretation_required=True,
    ) -> dict[str, Any]:
        path = Path(path)
        source_records = list(sources) or [{"kind": "file", "name": path.name}]
        material = self.universe.publish(
            command_id=operation_id, scope=scope, kind=kind, title=title or path.name,
            source_path=path, object_id=object_id, expected_version=base_version,
            sources=source_records, metadata=metadata,
        )
        result = {"material": material, "representation": None}
        if text_representation is not None:
            result["representation"] = self.universe.publish(
                command_id=f"{operation_id}:representation", scope=scope,
                kind="representation", title=title or path.name, text=text_representation,
                sources=[{"ref": material["ref"]}],
                relations=[{"predicate": "derived_from", "target": material["ref"]}],
            )
        files = self._files()
        result = files.publish_result(result, scope=scope, source_path=path) if files else result
        # Parsing the retained original is independent of model availability.
        result["interpretation_acquisition"] = self.prepare_acquisition(
            [{"ref": material["ref"]}], scope=scope, operation_id=operation_id + ":interpretation",
            interpretation_spec=interpretation_spec, interpretation_required=interpretation_required)
        return result

    def submit(self, task_id: str, spec: RunSpec, *, operation_id: str,
               working_directory: str = ".", actor: str = "Knowledge") -> RunSnapshot | None:
        """Recover unacknowledged creates, then return the current Run snapshot.

        A replayed create returns the original acceptance, not current progress.
        Store its acknowledgement before get so a lost read never resubmits an
        already acknowledged command. A lost create reply reuses the saved ID.
        """
        self.prepare_submission(task_id, spec, operation_id=operation_id,
                                working_directory=working_directory, actor=actor)
        return self.resume_submission(task_id)

    def prepare_submission(self, task_id: str, spec: RunSpec, *, operation_id: str,
                           working_directory: str = ".", actor: str = "Knowledge",
                           initial_context_refresh=None, own_workspace=False) -> dict:
        """Freeze a native request locally; dispatch and model work are separate."""
        if not task_id or not operation_id:
            raise ValueError("task_id and operation_id are required")
        spec = deepcopy(spec)
        if working_directory != "." or "working_directory" not in spec:
            spec["working_directory"] = working_directory
        encoded = _json(spec)
        row = self.db.execute("SELECT rowid AS sequence,* FROM knowledge_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
        if row is None:
            with self._transaction(task_id, owners=(("knowledge-run", spec["run_id"]), ("knowledge-command", operation_id))):
                row = self.db.execute("SELECT rowid AS sequence,* FROM knowledge_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
                if row is None:
                    collision = self.db.execute("SELECT task_id FROM knowledge_tasks WHERE run_id=:run_id OR command_id=:command_id",
                                                dict(run_id=spec["run_id"], command_id=operation_id)).fetchone()
                    if collision:
                        raise UniverseConflict("conflict", "Run or command identity already belongs to another Knowledge task")
                    self.db.execute("""INSERT INTO knowledge_tasks(task_id,run_id,command_id,spec_json,actor)
                        VALUES(:task_id,:run_id,:command_id,:spec_json,:actor)""",
                        dict(task_id=task_id, run_id=spec["run_id"], command_id=operation_id, spec_json=encoded, actor=actor))
                    if own_workspace:
                        from .execution import prepare_workspace
                        sequence = self.db.execute("SELECT rowid FROM knowledge_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()[0]
                        prepare_workspace(spec, f"inquiry-{sequence:06d}")
                        self.db.execute("UPDATE knowledge_tasks SET spec_json=:spec WHERE task_id=:task_id",
                                        {"spec": _json(spec), "task_id": task_id})
                    if initial_context_refresh is None:
                        from ..context.measurement import needs_initial_refresh
                        initial_context_refresh = needs_initial_refresh(spec)
                    if initial_context_refresh:
                        from ..ttcs._runs import RunBindings
                        RunBindings.reserve(self.db, self.tasks()._owner(task_id), task_id, spec,
                                            initial_context_refresh=True, create_command_id=operation_id)
        if row is not None:
            saved = metadata(json.loads(row["spec_json"]))
            if own_workspace and metadata(spec) != saved:
                from .execution import prepare_workspace, task_directory
                name = f"inquiry-{row['sequence']:06d}"
                if saved.get("working_directory") == task_directory(spec, name):
                    prepare_workspace(spec, name)
            comparable = {"working_directory": ".", **saved}
            if _json(comparable) != _json(metadata(spec)) or row["command_id"] != operation_id or row["actor"] != actor:
                raise UniverseConflict("conflict", "Knowledge task identity already has a different request")
            # Old accepted commands omitted the default. Recovery must replay
            # their exact bytes rather than changing the Harness command hash.
            spec = saved
        return self.get_task(task_id)

    def _dispatch_submission(self, task, *, check, observe=True):
        from .task_cancellation import pending
        from .task_receipts import reject, saved
        from ..ttcs._runs import NotReady
        result = saved(self, task["task_id"])
        if result is not None:
            if result["status"] == "cancelled":
                raise NotReady("Knowledge task was cancelled before native creation")
            return None
        if self.gateway is None:
            raise RuntimeError("Knowledge research requires a RunGateway")
        task_id, actor, run_id = task["task_id"], task["actor"], task["run_id"]
        snapshot = None
        if not task["acknowledged"]:
            if pending(self, task_id) is not None:
                raise NotReady("Reconcile the Knowledge owner's pending cancellation before native creation")
            spec = task["spec"] if "spec" in task else self.get_task(task_id)["spec"]
            if self.on_run_prepared is not None:
                self.on_run_prepared(spec, actor)
            command = self.db.execute("""SELECT command_id,payload FROM auxiliary_commands
                WHERE command_id=:command AND owner=:owner AND branch_id=:branch AND operation='create'""",
                {"command": task["operation_id"], "owner": self.tasks()._owner(task_id), "branch": task_id}).fetchone()
            options = {"initial_context_refresh": True} if command and json.loads(command["payload"]).get("initial_context_refresh") else {}
            try:
                snapshot = self.gateway.create(spec, task["operation_id"], **options)
            except HarnessError as error:
                if error.status != 400 or error.error.get("code") != "invalid_request":
                    raise
                try:
                    snapshot = self.gateway.get(spec["run_id"])
                except HarnessError as missing:
                    if missing.status != 404:
                        raise error from missing
                    if reject(self, task, error, check):
                        return None
                    raise error
                if any(snapshot["spec"][key] != spec[key] for key in ("run_id", "scope", "domain")):
                    from .task_catalog import KnowledgeResultError
                    raise KnowledgeResultError("Knowledge creation observed a different Run owner") from error
            check()
            with self._transaction(task_id):
                self.db.execute("UPDATE knowledge_tasks SET acknowledged=1 WHERE task_id=:task_id", {"task_id": task_id})
                if command:
                    self.db.execute("UPDATE auxiliary_commands SET delivered=1 WHERE command_id=:command",
                                    {"command": command["command_id"]})
        if observe:
            snapshot = self.gateway.get(run_id)
        if snapshot is not None:
            self.trace().observe(task_id, snapshot)
        return snapshot

    def get_task(self, task_id: str, *, include_spec=True) -> dict[str, Any]:
        columns = "task_id,run_id,command_id,actor,acknowledged,result_ref_json"
        if include_spec:
            columns += ",spec_json"
        row = self.db.execute(f"SELECT {columns} FROM knowledge_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
        if row is None:
            raise KeyError(task_id)
        return {"task_id": row["task_id"], "run_id": row["run_id"], "operation_id": row["command_id"],
                **({"spec": metadata(json.loads(row["spec_json"]))} if include_spec else {}),
                "actor": row["actor"], "acknowledged": bool(row["acknowledged"]),
                "result_ref": json.loads(row["result_ref_json"]) if row["result_ref_json"] else None}

    def resume_submission(self, task_id: str) -> RunSnapshot | None:
        with self._submission_lock(task_id) as check:
            snapshot = self._dispatch_submission(self.get_task(task_id, include_spec=False), check=check)
            check()
            return snapshot

    def cancel(self, task_id, *, scope, command_id, session_id=None):
        """Cancel through the logical owner, adopting an exact legacy submission if needed."""
        from ._storage import normalize_scope
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("command_id must be nonempty text")
        tasks = self.tasks()
        binding = self.db.execute("""SELECT task_id FROM knowledge_agent_tasks
            WHERE task_id=:task OR current_task_id=:task ORDER BY CASE WHEN task_id=:task THEN 0 ELSE 1 END LIMIT 1""",
            {"task": task_id}).fetchone()
        if binding:
            task_id = binding["task_id"]
        else:
            task = self.get_task(task_id)
            if normalize_scope(task["spec"]["scope"]) != normalize_scope(scope) or task["spec"]["domain"].get("session_id") != session_id:
                raise KeyError(task_id)
            tasks.prepare(task_id, task["spec"], operation_id=task["operation_id"], actor=task["actor"])
        owner = {"scope": scope, "session_id": session_id}
        value = tasks.get(task_id, **owner)
        if value.get("result_ref") is None and value.get("native_created") is not False:
            tasks.control(task_id, "cancel", command_id=command_id, **owner)
        return tasks.advance(task_id, include_receipt=True, **owner)

    def _submission_lock(self, task_id):
        from ._storage import identity, operation_lock
        path = local_path(self.state_path)
        lock = path.with_name(path.name + ".submissions") / (identity(task_id) + ".lock")
        return operation_lock(self.state_path, lock, "knowledge-submission", task_id)

    def pending_ids(self) -> list[str]:
        """Tasks without a durable published result, independent of parent Runs.

        This includes unacknowledged submissions and saved terminal outcomes
        whose publication still needs recovery. resume_submission restores the
        former; collect publishes outcomes and removes them from this view.
        """
        return [row[0] for row in self.db.execute("""SELECT task_id FROM knowledge_tasks
            WHERE result_ref_json IS NULL AND cancellation_json IS NULL ORDER BY rowid""")]

    def collect(self, task_id: str) -> dict[str, Any]:
        """Publish a terminal Harness observation, not a claim of search completeness."""
        from .task_receipts import preparation_receipt, publish
        row = self.db.execute("""SELECT run_id,actor,command_id,cancellation_json,outcome_json,coverage_json,
            result_ref_json,CASE WHEN result_ref_json IS NULL THEN spec_json END AS spec_json
            FROM knowledge_tasks WHERE task_id=:task_id""", {"task_id": task_id}).fetchone()
        if row is None:
            raise KeyError(task_id)
        snapshot = json.loads(row["outcome_json"]) if row["outcome_json"] else None
        if preparation_receipt(row, snapshot) is not None:
            return {**publish(self, task_id), "task_id": task_id}
        coverage = json.loads(row["coverage_json"]) if row["coverage_json"] else None
        evidence = {"coverage": coverage} if coverage is not None else {}
        if row["result_ref_json"]:
            self.trace().observe(task_id, snapshot)
            return {"task_id": task_id, "run_id": row["run_id"], "status": snapshot["status"],
                    "result_ref": json.loads(row["result_ref_json"]), "snapshot": snapshot, **evidence}
        spec = metadata(json.loads(row["spec_json"]))
        if not row["outcome_json"]:
            if self.gateway is None:
                raise RuntimeError("Knowledge research requires a RunGateway")
            snapshot = self.gateway.get(row["run_id"])
            from .execution import observe_tools
            snapshot = observe_tools(self, snapshot, row["actor"])
            self.trace().observe(task_id, snapshot)
            recovery = self.on_run_observed(snapshot, row["actor"]) if self.on_run_observed is not None else None
            self.trace().observe_recovery(task_id, snapshot, recovery)
            if snapshot["status"] not in {"completed", "failed", "cancelled"}:
                result = {"task_id": task_id, "run_id": row["run_id"], "status": snapshot["status"], "result_ref": None, "snapshot": snapshot}
                coverage = self._coverage().for_task(task_id, scope=spec["scope"])
                if coverage is not None:
                    result["coverage"] = coverage
                if recovery is not None:
                    result["context_recovery"] = recovery
                return result
            with self._transaction(task_id):
                coverage = self._coverage().for_task(task_id, scope=spec["scope"])
                self.db.execute("UPDATE knowledge_tasks SET outcome_json=:outcome,coverage_json=:coverage WHERE task_id=:task_id AND outcome_json IS NULL",
                                dict(outcome=_json(snapshot), coverage=_json(coverage) if coverage is not None else None, task_id=task_id))
                saved = self.db.execute("SELECT outcome_json,coverage_json FROM knowledge_tasks WHERE task_id=:task_id",
                                        {"task_id": task_id}).fetchone()
                snapshot = json.loads(saved["outcome_json"])
                coverage = json.loads(saved["coverage_json"]) if saved["coverage_json"] else None
                evidence = {"coverage": coverage} if coverage is not None else {}
        result_identity = hashlib.sha256(_json([spec["scope"], row["run_id"], row["command_id"]]).encode()).hexdigest()
        material_refs = {_json(item["material_ref"]): item["material_ref"]
            for assessment in (coverage or {}).get("assessments", [])
            for item in assessment["verification"]["materials"] if item["status"] == "verified"}
        published = self.universe.publish(
            command_id=f"knowledge-result:{result_identity}", scope=spec["scope"], kind="knowledge_result",
            title=f"Knowledge task {task_id}", text=_json({**snapshot, **evidence}), media_type="application/json",
            metadata={"task_id": task_id, "run_id": row["run_id"], "run_status": snapshot["status"], "usage": snapshot.get("usage")},
            sources=[{"kind": "harness_run", "run_id": row["run_id"], "through_event": snapshot.get("last_event_seq")},
                     *({"ref": ref} for ref in material_refs.values())],
            relations=[{"predicate": "uses_material", "target": ref} for ref in material_refs.values()],
        )
        with self._transaction(task_id):
            self.db.execute("UPDATE knowledge_tasks SET result_ref_json=:result_ref WHERE task_id=:task_id",
                            dict(result_ref=_json(published["ref"]), task_id=task_id))
        return {"task_id": task_id, "run_id": row["run_id"], "status": snapshot["status"], "result_ref": published["ref"], "snapshot": snapshot, **evidence}
