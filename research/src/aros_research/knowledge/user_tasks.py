"""User-owned semantic requests over the existing material reading engines."""
from copy import deepcopy
from datetime import datetime, timezone
import json

from ..database import local_path
from ..storage.sql import json_text
from ..ttcs._runs import RunBindings
from ._storage import encoded, identity, normalize_scope, operation_lock, scope_filter
from .client import UniverseConflict, UniverseNotFound
from .overview import _ref


KINDS = {"overview", "synthesis", "map", "organize"}
TERMINAL = {"ready", "partial", "failed", "cancelled"}
STATUSES = TERMINAL | {"awaiting_model", "pending", "running", "waiting", "paused"}


def _now():
    return datetime.now(timezone.utc).isoformat()


def _request(kind, request):
    if kind not in KINDS or not isinstance(request, dict):
        raise ValueError("A user Knowledge task needs kind=overview|synthesis|map|organize and a request")
    if kind == "organize":
        from .organization import request as organization_request
        return organization_request(request)
    allowed = {"title", "question", "context", "request_context", "topic", "selection"}
    allowed |= {"material_ref", "representation_ref", "detail"} if kind == "overview" else {"materials", "previous_ref"}
    if kind == "map":
        allowed |= {"query", "category"}
    if set(request) - allowed:
        raise ValueError("User Knowledge requests contain source refs and research context, not execution configuration")
    result = deepcopy(request)
    if "request_context" in result:
        if "context" in result and result["context"] != result["request_context"]:
            raise ValueError("context and request_context disagree")
        result["context"] = result.pop("request_context")
    for name in ("title", "question", "topic"):
        if result.get(name) is not None and (not isinstance(result[name], str) or not result[name].strip()):
            raise ValueError(name + " must be nonempty text")
    if kind == "overview":
        result["material_ref"] = _ref(result.get("material_ref"))
        result["representation_ref"] = _ref(result["representation_ref"]) if result.get("representation_ref") is not None else None
        if result.get("detail", "overview") not in {"overview", "detailed"}:
            raise ValueError("detail must be overview or detailed")
    else:
        collecting = kind == "map" and result.get("selection", {}).get("phase") == "collecting"
        if (not result.get("question") or not isinstance(result.get("materials"), list)
                or not result["materials"] and not collecting):
            raise ValueError("Synthesis/map needs a question and frozen material versions")
        selected = []
        for item in result["materials"]:
            if not isinstance(item, dict) or set(item) - {"material_ref", "representation_ref", "overview_ref"}:
                raise ValueError("Each selected material needs exact source versions")
            value = {name: _ref(item.get(name)) for name in ("material_ref", "representation_ref")}
            if item.get("overview_ref") is not None:
                value["overview_ref"] = _ref(item["overview_ref"])
            selected.append(value)
        if len({encoded([item["material_ref"], item["representation_ref"]]) for item in selected}) != len(selected):
            raise ValueError("Select each material/representation pair once")
        result["materials"] = selected
        if result.get("previous_ref") is not None:
            result["previous_ref"] = _ref(result["previous_ref"])
    encoded(result)
    return result


class UserKnowledgeTasks:
    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db
        self.root = local_path(knowledge.state_path).parent / "knowledge-user-tasks"

    def _configuration(self):
        from .user_config import UserKnowledgeConfig
        return UserKnowledgeConfig(self.knowledge)

    def _row(self, operation_id, scope):
        row = self.db.execute("SELECT * FROM knowledge_user_tasks WHERE key=:key",
            {"key": identity([normalize_scope(scope), operation_id])}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        return dict(row)

    @staticmethod
    def _child_id(row):
        return "user-knowledge:" + row["key"]

    def _child(self, row):
        return self.knowledge._overviews() if row["kind"] == "overview" else self.knowledge._syntheses()

    def _project(self, row, result=None):
        from .control_state import HELD, user_state
        scope = json.loads(row["scope_json"])
        result = result if result is not None else json.loads(row["result_json"]) if row["result_json"] else None
        status = (result or {}).get("status", row["status"])
        status = {"paused": "waiting", "unavailable": "failed"}.get(status, status)
        control = user_state(self.knowledge, row)
        if control in HELD and status != "ready":
            status = control
        owner_scope = {key: scope[key] for key in ("user_id", "workspace_id")}
        from .user_config import UserKnowledgeConfig
        return {"operation_id": row["operation_id"], "kind": row["kind"], "scope": scope,
            "owner": {"kind": "user_knowledge", "scope": owner_scope,
                      "budget_group_id": row["budget_group_id"] or UserKnowledgeConfig._group_id(owner_scope)},
            "status": status, "waiting_reason": "user_" + control if control in HELD and status != "ready"
                else "model_not_configured" if status == "awaiting_model"
                else (result or {}).get("waiting_reason"),
            "configuration_revision": row["configuration_revision"], "request": json.loads(row["request_json"]),
            "result": result, "error": json.loads(row["error_json"]) if row["error_json"] else None,
            "created_at": row["created_at"], "updated_at": row["updated_at"]}

    def prepare(self, *, scope, operation_id, kind, request, parent_acquisition_key=None):
        configured = self._configuration().get(scope, include_usage=False)["configured"]
        result = self._prepare(scope=scope, operation_id=operation_id, kind=kind, request=request, configured=configured,
                               parent_acquisition_key=parent_acquisition_key)
        if kind == "organize":
            from .maintenance import KnowledgeMaintenance
            KnowledgeMaintenance(self.knowledge).register(scope)
        return result

    def _prepare(self, *, scope, operation_id, kind, request, configured, parent_acquisition_key=None):
        """Persist an admission together with a calling domain's source binding."""
        scope = normalize_scope(scope)
        if not isinstance(operation_id, str) or not operation_id.strip():
            raise ValueError("operation_id must be nonempty text")
        request = _request(kind, request)
        key = identity([scope, operation_id])
        collecting = kind == "map" and request.get("selection", {}).get("phase") == "collecting"
        status = "pending" if collecting or configured else "awaiting_model"
        now = _now()
        with self.db.transaction(write=True, owner=("knowledge-user-task", key)):
            old = self.db.execute("SELECT kind,request_json FROM knowledge_user_tasks WHERE key=:key", {"key": key}).fetchone()
            old_request = json.loads(old["request_json"]) if old else None
            same_selection = (old is not None and kind == old["kind"] == "map"
                and request.get("selection", {}).get("input") is not None
                and old_request.get("selection", {}).get("input") == request["selection"]["input"])
            # A display title added by a newer importer does not change saved work.
            same_request = old_request is not None and (
                {name: value for name, value in old_request.items() if name != "title"}
                == {name: value for name, value in request.items() if name != "title"})
            if old and (old["kind"] != kind or not same_request) and not same_selection:
                raise UniverseConflict("conflict", "User Knowledge operation already has a different request")
            self.db.execute("""INSERT INTO knowledge_user_tasks
                (key,operation_id,scope_json,kind,request_json,status,created_at,updated_at,parent_acquisition_key)
                VALUES(:key,:operation,:scope,:kind,:request,:status,:now,:now,:parent)
                ON CONFLICT(key) DO NOTHING""", {"key": key, "operation": operation_id, "scope": encoded(scope),
                    "kind": kind, "request": encoded(request), "status": status, "now": now,
                    "parent": parent_acquisition_key})
        return self.get(operation_id, scope=scope)

    def get(self, operation_id, *, scope):
        budget_group = json_text(self.db.dialect, "spec_json", "budget_group_id")
        row = self.db.execute(f"""SELECT key,operation_id,scope_json,kind,request_json,status,parent_acquisition_key,
            configuration_revision,result_json,error_json,created_at,updated_at,
            CASE WHEN spec_json IS NULL THEN 0 ELSE 1 END AS has_spec,{budget_group} AS budget_group_id
            FROM knowledge_user_tasks WHERE key=:key""",
            {"key": identity([normalize_scope(scope), operation_id])}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        result = None
        if row["has_spec"] and not row["error_json"]:
            try:
                if row["kind"] == "organize":
                    from .organization import result as organization_result
                    result = organization_result(self, row)
                else:
                    result = self._child(row).get(self._child_id(row), scope=json.loads(row["scope_json"]))
            except KeyError:
                pass
        if result and result["status"] == "ready" and row["status"] in {"pending", "running", "waiting"}:
            result = None
        return self._project(row, result)

    def list(self, *, scope, before=None, limit=50, kind=None, status=None):
        scope = normalize_scope(scope)
        if type(limit) is not int or not 1 <= limit <= 200 or (before is not None and (type(before) is not int or before < 1)):
            raise ValueError("limit must be 1..200 and before a positive cursor")
        if kind is not None and kind not in KINDS or status is not None and status not in STATUSES:
            raise ValueError("Unknown user task kind or status")
        from .user_task_views import page
        return page(self.knowledge, scope=scope, before=before, limit=limit, kind=kind, status=status)

    def batches(self, operation_id, *, scope, before=None, limit=50):
        row = self.db.execute("""SELECT key,operation_id,scope_json,kind,request_json,status
            FROM knowledge_user_tasks WHERE key=:key""",
            {"key": identity([normalize_scope(scope), operation_id])}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        if row["kind"] != "organize":
            raise ValueError("Material batches belong to an organization task")
        if "topic_ref" in json.loads(row["request_json"]):
            if type(limit) is not int or not 1 <= limit <= 100 or before is not None and (type(before) is not int or before < 0):
                raise ValueError("Use limit 1..100 and a nonnegative before cursor")
            from .organization_update import result
            value = result(self, row)
            return {"items": [{"cursor": 0, "task_id": value["task_id"], "run_id": value.get("run_id"),
                "status": value["status"], "material_count": value["progress"]["total"],
                "result_ref": value.get("result_ref"),
                **{name: value[name] for name in ("waiting_reason", "error") if name in value}}]
                if "task_id" in value and before is None else [], "next_before": None}
        from .organization_views import batches
        return batches(self, row, before=before, limit=limit)

    def pending(self, *, scope=None):
        from .control_state import pending_control_sql, user_state_sql
        where, values = (scope_filter(self.db.dialect, "t.scope_json", normalize_scope(scope),
                        exact_scope=self.knowledge.exact_scope) if scope is not None else ("1=1", {}))
        owner = " AND ".join(f"{json_text(self.db.dialect, 'c.scope_json', name)}="
                             f"{json_text(self.db.dialect, 't.scope_json', name)}"
                             for name in ("user_id", "workspace_id"))
        model = json_text(self.db.dialect, "c.config_json", "model")
        rows = self.db.execute(f"""SELECT t.operation_id,t.scope_json FROM knowledge_user_tasks t
            WHERE {where} AND (({user_state_sql('t')}='active' AND (t.status IN ('pending','running','waiting') OR
                (t.status='awaiting_model' AND EXISTS (SELECT 1 FROM knowledge_user_config c
                    WHERE {owner} AND {model} IS NOT NULL)))) OR
                {pending_control_sql("'knowledge-user-task:' || t.key")}) ORDER BY t.sequence""", values)
        return [{"operation_id": row["operation_id"], "scope": json.loads(row["scope_json"])} for row in rows]

    def _save(self, key, status, *, result=None, error=None):
        with self.db.transaction(write=True, owner=("knowledge-user-task", key)):
            self.db.execute("""UPDATE knowledge_user_tasks SET status=:status,result_json=:result,error_json=:error,
                updated_at=:now WHERE key=:key""", {"key": key, "status": status, "now": _now(),
                    "result": encoded(result) if result is not None else None,
                    "error": encoded(error) if error is not None else None})

    def _freeze(self, row, scope, check):
        if row["spec_json"]:
            return json.loads(row["spec_json"])
        configuration = self._configuration()
        before = configuration.get(scope, include_usage=False)
        spec = configuration.spec(scope, row["operation_id"], configuration=before)
        if spec is None:
            self._save(row["key"], "awaiting_model")
            return None
        if normalize_scope(spec["scope"]) != scope or spec["domain"].get("session_id") or not spec.get("budget_group_id"):
            raise ValueError("User Knowledge configuration must provide its own scoped Run and shared allowance")
        check()
        with self.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
            self.db.execute("""UPDATE knowledge_user_tasks SET spec_json=:spec,configuration_revision=:revision,
                status='pending',updated_at=:now WHERE key=:key AND spec_json IS NULL""",
                {"key": row["key"], "spec": encoded(spec), "revision": before["revision"], "now": _now()})
        return spec

    def resume(self, operation_id, *, scope):
        row = self._row(operation_id, scope)
        key, scope = row["key"], json.loads(row["scope_json"])
        with operation_lock(self.knowledge.state_path, self.root / (key + ".lock"), "knowledge-user-task", key) as check:
            row = self._row(operation_id, scope)
            self._flush_controls(key, check)
            from .control_state import user_state
            if user_state(self.knowledge, row) != "active":
                return self.get(operation_id, scope=scope)
            # Explicitly resumed partial work may reconcile a saved completed
            # result. The child owns recovery; it does not rerun finished calls.
            if row["status"] in TERMINAL and row["status"] != "partial":
                return self.get(operation_id, scope=scope)
            if row["kind"] == "organize":
                from .organization import advance
                return advance(self, row, scope, check)
            request = json.loads(row["request_json"])
            if row["kind"] == "map" and request.get("selection", {}).get("phase") == "collecting":
                from .library_maps import advance_selection
                try:
                    request = advance_selection(self.knowledge, scope=scope, request=request)
                except (ValueError, UniverseNotFound) as error:
                    check()
                    self._save(key, "failed", error={"message": str(error)})
                    return self.get(operation_id, scope=scope)
                check()
                with self.db.transaction(write=True, owner=("knowledge-user-task", key)):
                    self.db.execute("UPDATE knowledge_user_tasks SET request_json=:request,updated_at=:now WHERE key=:key",
                                    {"key": key, "request": encoded(request), "now": _now()})
                if request["selection"]["phase"] == "collecting":
                    return self.get(operation_id, scope=scope)
            spec = self._freeze(row, scope, check)
            if spec is None:
                return self.get(operation_id, scope=scope)
            context = request.get("context")
            if request.get("topic") or row["kind"] == "overview" and request.get("question"):
                context = {**{name: request[name] for name in ("topic", "question") if name in request}, "context": context}
            try:
                child, child_id = self._child(row), self._child_id(row)
                try:
                    child.get(child_id, scope=scope)
                except KeyError:
                    if row["kind"] == "overview":
                        child.prepare(request["material_ref"], request["representation_ref"], scope=scope,
                            operation_id=child_id, spec=spec, request_context=context, detail=request.get("detail", "overview"))
                    else:
                        child.prepare(request["materials"], scope=scope, operation_id=child_id, spec=spec,
                            question=request["question"], request_context=context, previous_ref=request.get("previous_ref"))
                result = child.resume(child_id, scope=scope)
            except (ValueError, UniverseNotFound) as error:
                check()
                self._save(key, "failed", error={"message": str(error)})
            else:
                check()
                status = {"paused": "waiting", "unavailable": "failed"}.get(result["status"], result["status"])
                self._save(key, status, result=result)
        return self.get(operation_id, scope=scope)

    def continue_task(self, operation_id, *, scope, command_id):
        from .user_controls import resume_user
        result = resume_user(self, operation_id, scope=scope, command_id=command_id)
        if result is not None:
            return result
        return self._continue_task(operation_id, scope=scope, command_id=command_id)

    def control(self, operation_id, action, *, scope, command_id):
        from .user_controls import control_user
        return control_user(self, operation_id, action, scope=scope, command_id=command_id)

    def _continue_task(self, operation_id, *, scope, command_id):
        row = self._row(operation_id, scope)
        key = row["key"]
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("command_id must be nonempty text")
        owner = "knowledge-user-task:" + key
        command = "aux-" + identity([owner, "continue", command_id])
        with operation_lock(self.knowledge.state_path, self.root / (key + ".lock"), "knowledge-user-task", key) as check:
            if row["kind"] == "organize":
                from .organization import continue_task
                continue_task(self, self._row(operation_id, scope), scope, command_id, check)
                return self.get(operation_id, scope=scope)
            from .stage_continuation import continue_failed
            accepted = self.db.execute("SELECT 1 FROM auxiliary_commands WHERE command_id=:id", {"id": command}).fetchone()
            if not accepted:
                task = self.get(operation_id, scope=scope)
                runs = []
                if task["status"] == "waiting":
                    overview = row["kind"] == "overview"
                    table = "knowledge_overview_stages" if overview else "knowledge_synthesis_stages"
                    column = "run_task_id" if overview else "run_id"
                    child_key = identity([json.loads(row["scope_json"]), self._child_id(row)])
                    runs = [item[0] for item in self.db.execute(f"""SELECT {column} FROM {table}
                        WHERE task_key=:key AND output_json IS NULL AND error_json IS NULL AND {column} IS NOT NULL
                        ORDER BY level,position""", {"key": child_key})]
                if not continue_failed(self, self._row(operation_id, scope), scope, command_id, check, resume_runs=runs):
                    check()
                    with self.db.transaction(write=True, owner=("knowledge-user-task", key)):
                        RunBindings.enqueue(self.db, owner, "continue", "resume", {"run_ids": runs}, command_id)
        return self.resume(operation_id, scope=scope)

    def _flush_controls(self, key, check):
        from .user_controls import flush
        owner = "knowledge-user-task:" + key
        flush(self.knowledge, owner, check)
        rows = self.db.execute("""SELECT command_id,payload FROM auxiliary_commands
            WHERE owner=:owner AND delivered=0 AND operation<>'work_control' ORDER BY ordinal""", {"owner": owner}).fetchall()
        for row in rows:
            for run in json.loads(row["payload"])["run_ids"]:
                check()
                state = self.knowledge.gateway.state(run)
                if state["status"] not in {"completed", "cancelled", "failed"}:
                    from ..support_tool_errors import complete_resume, prepare_resume
                    native_command = row["command_id"] + ":" + run
                    prepare_resume(self.knowledge.state_path, run, native_command)
                    check()
                    self.knowledge.gateway.control(run, "resume", native_command)
                    check()
                    complete_resume(self.knowledge.state_path, run, native_command)
            check()
            with self.db.transaction(write=True, owner=("knowledge-user-task", key)):
                self.db.execute("UPDATE auxiliary_commands SET delivered=1 WHERE command_id=:id", {"id": row["command_id"]})
