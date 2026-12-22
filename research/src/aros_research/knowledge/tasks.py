"""Finite Knowledge tasks over the existing Harness and durable command outbox."""
from copy import deepcopy
from datetime import datetime, timezone
import json

from ..ttcs._runs import RunBindings, Conflict
from ..storage.sql import json_bool, json_text
from ._storage import encoded, identity, normalize_scope
from .task_results import response, source_contexts
from .task_title import first_input, title

UNSET = object()


def now():
    return datetime.now(timezone.utc).isoformat()


def _tool_projections(dialect):
    calls = json_text(dialect, "r.control_data", "snapshot", "pending_tool_calls")
    errors = json_text(dialect, "r.control_data", "observations", "tool_errors")
    return f"{calls} AS pending_calls_json,{errors} AS tool_errors_json"


class KnowledgeTasks:
    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db

    @staticmethod
    def _owner(task_id):
        return "knowledge-task:" + identity(task_id)

    def _row(self, task_id, scope, session_id, *, include_result=True):
        columns = ("*" if include_result else "task_id,scope_json,session_id,current_task_id,created_at,updated_at,"
                   "result_json IS NOT NULL AS has_result")
        row = self.db.execute(f"SELECT {columns} FROM knowledge_agent_tasks WHERE task_id=:task", {"task": task_id}).fetchone()
        if row is None or json.loads(row["scope_json"]) != normalize_scope(scope) or row["session_id"] != session_id:
            raise KeyError(task_id)
        return row

    def session_for(self, task_id, *, scope):
        row = self.db.execute("SELECT scope_json,session_id FROM knowledge_agent_tasks WHERE task_id=:task",
                              {"task": task_id}).fetchone()
        if row is None or json.loads(row["scope_json"]) != normalize_scope(scope):
            raise KeyError(task_id)
        return row["session_id"]

    def session_scope(self, task_id, *, scope, session_id):
        """Original task owner; the caller establishes its Research registration."""
        row = self.db.execute("SELECT scope_json,session_id FROM knowledge_agent_tasks WHERE task_id=:task",
                              {"task": task_id}).fetchone()
        if row is None or session_id is None or row["session_id"] != session_id:
            raise KeyError(task_id)
        saved = json.loads(row["scope_json"])
        if any(saved.get(key) != scope.get(key) for key in ("user_id", "workspace_id")):
            raise KeyError(task_id)
        return saved

    def has(self, task_id, *, scope, session_id=UNSET):
        row = self.db.execute("SELECT session_id FROM knowledge_agent_tasks WHERE task_id=:task AND scope_json=:scope",
                              {"task": task_id, "scope": encoded(normalize_scope(scope))}).fetchone()
        return row is not None and (session_id is UNSET or row["session_id"] == session_id)

    def owner(self, task_id):
        row = self.db.execute("SELECT scope_json,session_id FROM knowledge_agent_tasks WHERE task_id=:task",
                              {"task": task_id}).fetchone()
        return {"scope": json.loads(row["scope_json"]), "session_id": row["session_id"]} if row else None

    def context(self, task_id, *, scope, session_id=None):
        """The current task's Loop, without loading its contribution or Run spec."""
        if not self.has(task_id, scope=scope, session_id=session_id):
            raise KeyError(task_id)
        loop = json_text(self.db.dialect, "n.spec_json", "domain", "loop_id")
        row = self.db.execute(f"""SELECT {loop} AS loop_id FROM knowledge_agent_tasks t
            JOIN knowledge_tasks n ON n.task_id=t.current_task_id WHERE t.task_id=:task""",
            {"task": task_id}).fetchone()
        if row is None:
            raise KeyError(task_id)
        return {"loop_id": row["loop_id"]}

    def _command_event(self, task_id, command_id):
        kinds = ("input_requested", "pause_requested", "resume_requested", "cancel_requested", "continuation_requested")
        values = {"id" + str(i): identity([task_id, kind, command_id]) for i, kind in enumerate(kinds)}
        names = ",".join(":" + name for name in values)
        return self.db.execute(f"SELECT kind,payload_json FROM knowledge_task_events WHERE event_id IN ({names})", values).fetchone()

    def _unreceived_input(self):
        if self.db.dialect == "postgresql":
            status = "(CAST(r.control_data AS jsonb)->'observations'->'input_receipts'->c.command_id->>'status')"
        else:
            status = "json_extract(r.control_data,'$.observations.input_receipts.' || c.command_id || '.status')"
        # Cancellation settles delivery commands without discarding their input.
        return f"(c.delivered=0 OR {status} IN ('not_received','superseded'))"

    def _pending_input_count(self, native_task_id):
        return self.db.execute(f"""SELECT COUNT(*) FROM auxiliary_commands c
            JOIN auxiliary_runs r USING(owner,branch_id) WHERE c.owner=:owner
            AND c.branch_id=:branch AND c.operation='input' AND {self._unreceived_input()}""",
            {"owner": self._owner(native_task_id), "branch": native_task_id}).fetchone()[0]

    def retained_inputs(self, native_task_id):
        return self.db.execute(f"""SELECT c.command_id,c.payload FROM auxiliary_commands c
            JOIN auxiliary_runs r USING(owner,branch_id) WHERE c.owner=:owner
            AND c.branch_id=:branch AND c.operation='input' AND {self._unreceived_input()}
            ORDER BY c.ordinal""", {"owner": self._owner(native_task_id), "branch": native_task_id}).fetchall()

    def _event(self, task_id, kind, payload, command_id):
        event_id = identity([task_id, kind, command_id])
        body = encoded(payload)
        written = self.db.execute("""INSERT INTO knowledge_task_events(event_id,task_id,kind,payload_json,created_at)
            VALUES(:id,:task,:kind,:payload,:now) ON CONFLICT(event_id) DO NOTHING""",
            dict(id=event_id, task=task_id, kind=kind, payload=body, now=now())).rowcount
        if written == 1:
            return
        saved = self.db.execute("SELECT payload_json FROM knowledge_task_events WHERE event_id=:id", {"id": event_id}).fetchone()
        if saved[0] != body:
            raise Conflict("Task command already has different content")

    def prepare(self, task_id, spec, *, operation_id, actor="Knowledge", own_workspace=True):
        """Persist only. The same prepared task supports blocking and background callers."""
        scope, session_id = normalize_scope(spec["scope"]), spec["domain"].get("session_id")
        with self.db.transaction(write=True, owner=("knowledge-task", task_id),
                owners=(("knowledge-run", spec["run_id"]), ("knowledge-command", operation_id))):
            self.knowledge.prepare_submission(task_id, spec, operation_id=operation_id, actor=actor,
                                              own_workspace=own_workspace)
            timestamp = now()
            self.db.execute("""INSERT INTO knowledge_agent_tasks(task_id,scope_json,session_id,current_task_id,created_at,updated_at)
                VALUES(:task,:scope,:session,:task,:now,:now) ON CONFLICT(task_id) DO NOTHING""",
                dict(task=task_id, scope=encoded(scope), session=session_id, now=timestamp))
            self._row(task_id, scope, session_id, include_result=False)
            self._bind(task_id, task_id)
            self._event(task_id, "prepared", {"run_id": spec["run_id"], "actor": actor}, operation_id)
        return self.get(task_id, scope=scope, session_id=session_id)

    def _bind(self, task_id, native_task_id):
        task = self.knowledge.get_task(native_task_id)
        RunBindings.attach(self.db, self._owner(native_task_id), native_task_id, task["spec"])

    def get(self, task_id, *, scope, session_id=None, catalog_limit=None):
        """Read persisted observations without Host calls or private model configuration."""
        if catalog_limit is None:
            return self._get(task_id, scope, session_id)
        if type(catalog_limit) is not int or not 1 <= catalog_limit <= 100:
            raise ValueError("Use a catalog limit between 1 and 100")
        # Keep the current native owner, legacy fallback and result page in one snapshot.
        with self.db.transaction():
            return self._get(task_id, scope, session_id, catalog_limit)

    def _get(self, task_id, scope, session_id, catalog_limit=None):
        row = self._row(task_id, scope, session_id, include_result=catalog_limit is None)
        value = None
        if catalog_limit is not None and row["has_result"]:
            from .task_catalog import first_page
            value = first_page(self, task_id, row["current_task_id"], catalog_limit)
            if value is None:
                row = self._row(task_id, scope, session_id)
        status = json_text(self.db.dialect, "r.control_data", "snapshot", "status")
        waiting = json_text(self.db.dialect, "r.control_data", "snapshot", "waiting_reason")
        error = json_text(self.db.dialect, "r.control_data", "snapshot", "error")
        loop = json_text(self.db.dialect, "n.spec_json", "domain", "loop_id")
        question = first_input(self.db.dialect, "original.spec_json")
        task = self.db.execute(f"""SELECT n.run_id,{status} AS status,{waiting} AS waiting_reason,
            {error} AS error_json,{_tool_projections(self.db.dialect)},{loop} AS loop_id,{question} AS question FROM knowledge_tasks n
            JOIN knowledge_tasks original ON original.task_id=:original
            LEFT JOIN auxiliary_runs r ON r.run_id=n.run_id
            WHERE n.task_id=:task""", {"task": row["current_task_id"], "original": task_id}).fetchone()
        if task is None:
            raise KeyError(row["current_task_id"])
        if row.get("result_json"):
            from .task_catalog import describe
            value = json.loads(row["result_json"])
            catalog = describe(self, task_id, row["current_task_id"], value)
            if catalog is not None:
                value = {**value, "catalog": catalog}
        if value is None:
            value = {"task_id": task_id, "run_id": task["run_id"], "status": task["status"] or "pending",
                     "waiting_reason": task["waiting_reason"], "result_ref": None,
                     "error": self._error(task)}
        previous = self.db.execute("""SELECT payload_json FROM knowledge_task_events WHERE task_id=:task
            AND kind='continuation_requested' ORDER BY sequence DESC LIMIT 1""", {"task": task_id}).fetchone()
        continuation = json.loads(previous[0]) if previous else None
        return {**value, "title": title(task["question"]), "scope": json.loads(row["scope_json"]), "session_id": session_id,
                "loop_id": task["loop_id"],
                "pending_input_count": self._pending_input_count(row["current_task_id"]),
                "continuation": {"source_run_id": continuation["request"]["source_run_id"],
                    "source_result_ref": continuation["source_result_ref"],
                    "source_native_created": continuation.get("source_native_created", True)} if continuation else None,
                "created_at": row["created_at"], "updated_at": row["updated_at"]}

    def _error(self, row, *, published=False):
        native = json.loads(row["error_json"]) if row["error_json"] is not None else None
        if native is not None or published or (row["status"], row["waiting_reason"]) != ("waiting", "external_tools"):
            return native
        if row["pending_calls_json"] is None or row["tool_errors_json"] is None:
            legacy = self.db.execute("SELECT snapshot,observations FROM auxiliary_runs WHERE run_id=:run",
                                     {"run": row["run_id"]}).fetchone()
            if legacy is None or not legacy["snapshot"]:
                return None
            from ..external_tools import pending_tools
            snapshot = json.loads(legacy["snapshot"])
            if snapshot.get("error") is not None:
                return snapshot["error"]
            if (snapshot["status"], snapshot.get("waiting_reason")) != ("waiting", "external_tools"):
                return None
            pending = {call["tool_call_id"]: call["name"] for call in pending_tools(snapshot)}
            errors = json.loads(legacy["observations"]).get("tool_errors", {})
        else:
            pending, errors = json.loads(row["pending_calls_json"]), json.loads(row["tool_errors_json"])
        for call_id, value in errors.items():
            details = value["error"]["details"]
            if call_id in pending and details["tool_call_id"] == call_id and pending[call_id] == details["tool_name"]:
                return value["error"]
        return None

    def pending_native(self):
        """Internal worker mapping: schedule each logical task, skip its raw native ID."""
        uncreated = json_bool(self.db.dialect, "result_json", "native_created")
        receipt = json_text(self.db.dialect, "result_json", "result_ref")
        return [{"task_id": row["task_id"], "native_task_id": row["current_task_id"],
                 "scope": json.loads(row["scope_json"]), "session_id": row["session_id"]}
                for row in self.db.execute(f"""SELECT task_id,current_task_id,scope_json,session_id FROM knowledge_agent_tasks
                    WHERE result_json IS NULL OR ({uncreated} IS FALSE AND {receipt} IS NULL) ORDER BY created_at,task_id""")]

    def pending(self):
        return [{name: value for name, value in item.items() if name != "native_task_id"} for item in self.pending_native()]

    def current_receipt(self, task_id, *, scope, session_id=None):
        """Internal full observation; its logical task identity never becomes the successor ID."""
        row = self._row(task_id, scope, session_id)
        native = row["current_task_id"]
        observed = self.knowledge.collect(native)
        contribution = self._observe_result(task_id, row, observed)
        fields = ({"materials": contribution["materials"],
                   **{name: contribution[name] for name in ("syntheses", "documents", "references", "organization") if contribution.get(name)}}
                  if contribution is not None and "materials" in contribution else {})
        if contribution is not None and "pending_input_count" in contribution:
            fields["pending_input_count"] = contribution["pending_input_count"]
        if contribution is not None:
            from .task_catalog import describe
            catalog = describe(self, task_id, native, contribution)
            if catalog is not None:
                fields["catalog"] = catalog
        return {**observed, **fields, "task_id": task_id, "native_task_id": native}

    def result(self, task_id, *, scope, source_run_id, section, session_id=None, offset=0, limit=20):
        from .task_catalog import read
        return read(self, task_id, scope=scope, session_id=session_id, source_run_id=source_run_id,
                    section=section, offset=offset, limit=limit)

    def _status_columns(self):
        dialect = self.db.dialect

        def field(name):
            saved = json_text(dialect, "t.result_json", name)
            active = json_text(dialect, "r.control_data", "snapshot", name)
            if name == "error":
                return f"CASE WHEN t.result_json IS NOT NULL THEN {saved} ELSE {active} END"
            return f"COALESCE({saved},{active})"

        loop = json_text(dialect, "n.spec_json", "domain", "loop_id")
        uncreated = json_bool(dialect, "t.result_json", "native_created")
        planned = json_text(dialect, "t.result_json", "planned_run_id")
        return f"""t.task_id,CASE WHEN {uncreated} IS FALSE THEN NULL ELSE n.run_id END AS run_id,
            {planned} AS planned_run_id,COALESCE({field('status')},'pending') AS status,t.session_id,
            {loop} AS loop_id,{field('waiting_reason')} AS waiting_reason,{field('error')} AS error_json,
            {_tool_projections(dialect)},t.result_json IS NOT NULL AS has_result"""

    def status(self, task_id, *, scope, session_id=None):
        dialect = self.db.dialect
        observed = json_bool(dialect, "r.control_data", "observations", "has_usage")
        usage = json_text(dialect, "r.control_data", "observations", "usage")
        final = json_text(dialect, "r.control_data", "snapshot", "result_usage")
        saved = json_text(dialect, "t.result_json", "usage")
        row = self.db.execute(f"""SELECT {self._status_columns()},t.current_task_id,
            {json_text(dialect, 't.result_json', 'result_ref')} AS result_ref_json,
            (SELECT c.operation FROM auxiliary_commands c WHERE c.owner=r.owner AND c.branch_id=r.branch_id
             AND c.delivered=0 AND c.operation IN ('pause','resume','cancel')
             ORDER BY c.ordinal DESC LIMIT 1) AS pending_control,
            CASE WHEN {observed} THEN {usage} ELSE COALESCE({saved},{final}) END AS usage_json
            FROM knowledge_agent_tasks t JOIN knowledge_tasks n ON n.task_id=t.current_task_id
            LEFT JOIN auxiliary_runs r ON r.run_id=n.run_id
            WHERE t.task_id=:task AND t.scope_json=:scope""",
            {"task": task_id, "scope": encoded(normalize_scope(scope))}).fetchone()
        if row is None or row["session_id"] != session_id:
            raise KeyError(task_id)
        value = {key: row[key] for key in ("task_id", "run_id", "loop_id", "status", "waiting_reason")}
        value["error"] = self._error(row, published=row["has_result"])
        value["pending_input_count"] = self._pending_input_count(row["current_task_id"])
        if row["planned_run_id"]:
            value.update(planned_run_id=row["planned_run_id"], native_created=False)
        if row["result_ref_json"]:
            value["result_ref"] = json.loads(row["result_ref_json"])
        elif row["pending_control"]:
            value["pending_control"] = row["pending_control"]
        if row["usage_json"] and (known := json.loads(row["usage_json"])):
            value["run_usage"] = known
        return value

    def list(self, *, scope, session_id=UNSET, before=None, limit=50):
        if type(limit) is not int or not 1 <= limit <= 100 or (before is not None and (type(before) is not int or before < 1)):
            raise ValueError("Use limit 1..100 and a positive before cursor")
        conditions, values = ["t.scope_json=:scope", "e.kind='prepared'"], {"scope": encoded(normalize_scope(scope)), "limit": limit + 1}
        conditions.extend([
            """NOT EXISTS(SELECT 1 FROM knowledge_organization_items i
                JOIN knowledge_user_tasks u ON u.key=i.task_key
                WHERE i.child_task_id=t.task_id AND u.scope_json=t.scope_json)""",
            """NOT EXISTS(SELECT 1 FROM knowledge_user_tasks u
                WHERE SUBSTR(t.task_id,1,LENGTH('user-knowledge:'))='user-knowledge:'
                  AND u.key=SUBSTR(t.task_id,LENGTH('user-knowledge:')+1)
                  AND u.scope_json=t.scope_json)""",
        ])
        if session_id is not UNSET:
            conditions.append("t.session_id IS NULL" if session_id is None else "t.session_id=:session")
            if session_id is not None:
                values["session"] = session_id
        if before is not None:
            conditions.append("e.sequence<:before")
            values["before"] = before
        result_ref = json_text(self.db.dialect, "t.result_json", "result_ref")
        question = first_input(self.db.dialect, "original.spec_json")
        rows = self.db.execute(f"""SELECT {self._status_columns()},t.created_at,t.updated_at,
            COALESCE({result_ref},n.result_ref_json) AS result_ref_json,e.sequence,{question} AS question
            FROM knowledge_agent_tasks t JOIN knowledge_tasks n ON n.task_id=t.current_task_id
            JOIN knowledge_tasks original ON original.task_id=t.task_id
            LEFT JOIN auxiliary_runs r ON r.run_id=n.run_id
            JOIN knowledge_task_events e ON e.task_id=t.task_id
            WHERE {' AND '.join(conditions)} ORDER BY e.sequence DESC LIMIT :limit""", values).fetchall()
        items = [{**{name: row[name] for name in ("task_id", "run_id", "status", "session_id", "loop_id",
                    "created_at", "updated_at", "waiting_reason")},
                  "error": self._error(row, published=row["has_result"]),
                  "result_ref": json.loads(row["result_ref_json"]) if row["result_ref_json"] else None} for row in rows[:limit]]
        for item, row in zip(items, rows):
            item["title"] = title(row["question"])
            if row["planned_run_id"] is not None:
                item.update(planned_run_id=row["planned_run_id"], native_created=False)
        return {"items": items, "next_before": rows[limit - 1]["sequence"] if len(rows) > limit else None}

    def input(self, task_id, message, *, scope, command_id, session_id=None):
        self._validate_message(message)
        return self._command(task_id, "input", deepcopy(message), scope, session_id, command_id)

    @staticmethod
    def _validate_message(message):
        if (not isinstance(message, dict) or message.get("role") != "user" or not message.get("message_id")
                or not isinstance(message.get("content"), list) or not message["content"]):
            raise ValueError("Task input requires an identified user message with native content")

    def control(self, task_id, action, *, scope, command_id, session_id=None):
        if action not in {"pause", "resume", "cancel"}:
            raise ValueError("Task control requires pause, resume or cancel")
        return self._command(task_id, action, {}, scope, session_id, command_id)

    def _command(self, task_id, action, payload, scope, session_id, command_id):
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("command_id must be nonempty text")
        with self.db.transaction(write=True, owner=("knowledge-task", task_id)):
            row = self._row(task_id, scope, session_id, include_result=False)
            existing = self._command_event(task_id, command_id)
            if existing:
                if existing["kind"] != action + "_requested" or json.loads(existing["payload_json"]) != payload:
                    raise Conflict("Task command already has different content")
                return self.get(task_id, scope=scope, session_id=session_id)
            if row["has_result"]:
                raise Conflict("Task has a published result; new work needs an explicit continuation")
            RunBindings.enqueue(self.db, self._owner(row["current_task_id"]), row["current_task_id"], action, payload, command_id)
            self._event(task_id, action + "_requested", payload, command_id)
        return self.get(task_id, scope=scope, session_id=session_id)

    def continue_task(self, task_id, message, *, scope, command_id, source_run_id, session_id=None):
        from .task_continuation import prepare
        return prepare(self, task_id, message, scope=scope, command_id=command_id,
                       source_run_id=source_run_id, session_id=session_id)

    def has_continuation(self, task_id, command_id, *, scope, session_id=None):
        """Check saved command identity; continue_task still verifies its content."""
        self._row(task_id, scope, session_id, include_result=False)
        event = self._command_event(task_id, command_id)
        return bool(event and event["kind"] == "continuation_requested")

    def dispatch(self, task_id, *, scope, session_id=None):
        """Deliver saved commands in order; no tool handlers or model execution here."""
        self._dispatch(task_id, scope, session_id)
        return self.get(task_id, scope=scope, session_id=session_id)

    def _dispatch(self, task_id, scope, session_id):
        row = self._row(task_id, scope, session_id, include_result=False)
        if row["has_result"]:
            return
        outcome = self.db.execute("SELECT outcome_json IS NOT NULL FROM knowledge_tasks WHERE task_id=:task",
                                  {"task": row["current_task_id"]}).fetchone()
        if outcome[0]:
            return
        from .task_cancellation import reconcile
        with self.knowledge._submission_lock(row["current_task_id"]) as check:
            current = self._row(task_id, scope, session_id, include_result=False)
            if current["has_result"] or current["current_task_id"] != row["current_task_id"]:
                return
            if reconcile(self, task_id, current, check):
                return
            task = self.knowledge.get_task(row["current_task_id"], include_spec=False)
            snapshot = self.knowledge._dispatch_submission(task, check=check, observe=False)
            check()
        if snapshot is None and not task["acknowledged"]:
            return
        if snapshot is not None:
            with self.db.transaction(write=True, owner=("knowledge-task", task_id)):
                RunBindings._snapshot(self.db, snapshot["spec"]["run_id"], snapshot)
        owner = self._owner(row["current_task_id"])
        pending = self.db.execute("""SELECT 1 FROM auxiliary_commands
            WHERE owner=:owner AND branch_id=:branch AND delivered=0 AND operation!='trace_export' LIMIT 1""",
            {"owner": owner, "branch": row["current_task_id"]}).fetchone()
        if pending:
            current = self._row(task_id, scope, session_id, include_result=False)
            if current["current_task_id"] != row["current_task_id"] or current["has_result"]:
                return
            state = self.knowledge.gateway.state(task["run_id"])
            if state["status"] not in {"completed", "failed", "cancelled"}:
                RunBindings(self.knowledge.state_path, self.knowledge.gateway).flush(owner)

    def advance(self, task_id, *, scope, session_id=None, include_receipt=False):
        """Deliver commands and observe once; optionally return that full receipt."""
        self._dispatch(task_id, scope, session_id)
        if include_receipt:
            return self.current_receipt(task_id, scope=scope, session_id=session_id)
        row = self._row(task_id, scope, session_id, include_result=False)
        if row["has_result"]:
            value = self.get(task_id, scope=scope, session_id=session_id)
            if value.get("native_created") is not False or value["result_ref"] is not None:
                return value
        elif self._observation_current(row):
            return self.get(task_id, scope=scope, session_id=session_id)
        self.current_receipt(task_id, scope=scope, session_id=session_id)
        return self.get(task_id, scope=scope, session_id=session_id)

    def _observation_current(self, row):
        from ..auxiliary_recovery import at_capacity
        saved = self.db.execute("""SELECT n.run_id,n.actor,r.control_data FROM knowledge_tasks n
            JOIN auxiliary_runs r ON r.run_id=n.run_id WHERE n.task_id=:task""",
            {"task": row["current_task_id"]}).fetchone()
        observation = json.loads(saved["control_data"]).get("knowledge_observation")
        if observation is None:
            return False
        if self.knowledge.on_run_observed is not None and not observation.get("recovery_observed"):
            return False
        state = self.knowledge.gateway.state(saved["run_id"])
        if state.get("run_id", saved["run_id"]) != saved["run_id"]:
            raise ValueError("Harness state belongs to another Knowledge Run")
        if state["status"] in {"completed", "failed", "cancelled"}:
            return False
        if state["status"] == "waiting" and state.get("waiting_reason") == "external_tools":
            return False
        if any(state.get(key) != observation[key] for key in
               ("revision", "stream_after_seq", "status", "waiting_reason")):
            return False
        if observation["recovery_pending"] or at_capacity(state):
            return (self.knowledge.on_run_state is not None
                    and self.knowledge.on_run_state(state, saved["actor"]))
        if state.get("last_event_seq") == observation["last_event_seq"]:
            return True
        if state["status"] != "running" or not state.get("active_attempt_id"):
            return False
        if row["session_id"] is None:
            self.knowledge.trace().observe_cursor(row["current_task_id"], saved["run_id"], state["last_event_seq"])
        return True

    def _observe_result(self, task_id, row, observed):
        """Publish the logical contribution once, without changing its native outcome."""
        if row["result_json"]:
            return json.loads(row["result_json"])
        snapshot = observed["snapshot"]
        if snapshot is None:
            return None
        from .session_sources import resolve_scopes
        value = response(task_id, snapshot, observed["result_ref"], observed.get("coverage"),
                         contexts=source_contexts(self.knowledge.gateway, snapshot),
                         source_scopes=lambda refs: resolve_scopes(self.db, self.knowledge.universe,
                                                                  snapshot["spec"], refs)) if observed["result_ref"] else None
        with self.db.transaction(write=True, owner=("knowledge-task", task_id)):
            RunBindings._snapshot(self.db, snapshot["spec"]["run_id"], snapshot)
            control = json.loads(self.db.execute("SELECT control_data FROM auxiliary_runs WHERE run_id=:run",
                                                {"run": snapshot["spec"]["run_id"]}).fetchone()[0])
            observation = {key: snapshot.get(key) for key in
                           ("revision", "last_event_seq", "stream_after_seq", "status", "waiting_reason")}
            observation["recovery_pending"] = observed.get("context_recovery") is not None
            observation["recovery_observed"] = self.knowledge.on_run_observed is not None
            if control.get("knowledge_observation") != observation:
                control["knowledge_observation"] = observation
                self.db.execute("UPDATE auxiliary_runs SET control_data=:control WHERE run_id=:run",
                                {"control": encoded(control), "run": snapshot["spec"]["run_id"]})
            if value is not None:
                value["pending_input_count"] = self._pending_input_count(row["current_task_id"])
                written = self.db.execute("""UPDATE knowledge_agent_tasks SET result_json=:result,updated_at=:now
                    WHERE task_id=:task AND current_task_id=:native AND result_json IS NULL""",
                    dict(task=task_id, native=row["current_task_id"], result=encoded(value), now=now())).rowcount
                if written != 1:
                    current = self._row(task_id, json.loads(row["scope_json"]), row["session_id"])
                    if current["current_task_id"] != row["current_task_id"]:
                        return None
                    value = json.loads(current["result_json"])
                self._event(task_id, "result", value, row["current_task_id"])
                return value
        return None

    def events(self, task_id, *, scope, session_id=None, after=0, limit=50):
        self._row(task_id, scope, session_id, include_result=False)
        if type(after) is not int or after < 0 or type(limit) is not int or not 1 <= limit <= 100:
            raise ValueError("Use a nonnegative event cursor and limit between 1 and 100")
        rows = self.db.execute("""SELECT * FROM knowledge_task_events WHERE task_id=:task AND sequence>:after
            ORDER BY sequence LIMIT :limit""", dict(task=task_id, after=after, limit=limit)).fetchall()
        items = [{"sequence": row["sequence"], "event_id": row["event_id"], "kind": row["kind"],
                  "payload": json.loads(row["payload_json"]), "created_at": row["created_at"]} for row in rows]
        return {"items": items, "next_after": items[-1]["sequence"] if items else after}
