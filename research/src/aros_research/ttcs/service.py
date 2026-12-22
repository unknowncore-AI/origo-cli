from __future__ import annotations

import json

from aros_research.loop_compat import metadata
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Literal, Mapping, Sequence
from uuid import uuid4

from aros_research.database import connect, migrate
from aros_research.context.contribution import closing_policy
from aros_research.harness import RunGateway
from aros_research.storage.heads import HEADS
from aros_research.storage.sql import json_text
from ._runs import Conflict, NotReady, RunBindings, TERMINAL, digest, encode, pending_binding, project_run, transaction, usage_sum
from .prompts import role_prompt
from .results import collection_key, collection_ready, evidence, has_run_reader, legacy_evidence, prepare_reader
from .workflow import MaterialWorkflow
from .branches import configuration, input_recipients, retained_inputs, validate
from .materials import input_fields, source_reference

if TYPE_CHECKING:
    from aros_protocol import ContentBlock, Message, ModelConfig, RunBudget, Scope, ToolResult, ToolSpec


@dataclass(frozen=True)
class BranchSpec:
    branch_id: str
    role: Literal["Generator", "Verifier", "Reviewer", "Integrator"]
    model: ModelConfig
    tools: Sequence[ToolSpec]
    budget: RunBudget = field(default_factory=dict)
    external_tools: Sequence[str] = ()
    fallback_models: Sequence[ModelConfig] = ()
    budget_group_id: str | None = None
    goal: str | None = None
    depends_on: Sequence[str] = ()


ROLES = {
    "Generator": "Construct and compare candidate solutions. Use tools to obtain evidence, implement and experiment where useful.",
    "Verifier": "Independently check the claim and its assumptions. Reproduce calculations or run discriminating tests; retain counterexamples and unresolved parts.",
    "Reviewer": "Evaluate the argument, evidence and competing routes. Inspect source material and test consequential weaknesses rather than repeating conclusions.",
}
_ALL_LOOPS = object()


class TTCSService:
    def __init__(self, db_path: str | Path, gateway: RunGateway, *, on_run_prepared=None, on_run_observed=None,
                 model_update=None):
        self.on_run_prepared = on_run_prepared
        self.on_run_observed = on_run_observed
        self.model_update = model_update
        self.path, self.runs = db_path, RunBindings(db_path, gateway, before_create=self._register_run)
        self.material_work = MaterialWorkflow(self)
        db = connect(db_path)
        try:
            migrate(db, HEADS["ttcs"])
        finally:
            db.close()

    def branch_configuration(self, task_id, branch):
        selected = self.model_update(task_id, "TTCS/" + branch["role"]) if self.model_update else None
        return prepare_reader({**branch, **(selected or {})})

    def _register_run(self, owner, branch_id, spec):
        with transaction(self.path) as db:
            request = json.loads(db.execute("SELECT request FROM ttcs_tasks WHERE task_id=:task",
                                           {"task": owner.removeprefix("ttcs:")}).fetchone()[0])
            unit = db.execute("SELECT branch_id FROM ttcs_work_units WHERE task_id=:task AND unit_id=:unit",
                              {"task": owner.removeprefix("ttcs:"), "unit": branch_id}).fetchone()
        logical = unit["branch_id"] if unit else branch_id
        branches = [*request["branches"], *([request["integrator"]] if request.get("integrator") else [])]
        branch = next(branch for branch in branches if branch["branch_id"] == logical)
        from .files import prepare
        inputs = []
        if unit and request.get("scaling_directory"):
            plan = self.material_work.load(owner.removeprefix("ttcs:"), summary=True)
            from .materials import source_ids
            selected = source_ids(request, plan["record"], logical)
            rows = self.material_work.sources(owner.removeprefix("ttcs:"), selected, metadata_only=True)
            inputs = [{"task_id": row["task_id"], "source_id": row["source_id"], "ref": source_reference(row)}
                      for row in rows]
        prepare(self.runs.gateway, request, spec, branch, inputs=inputs)
        if unit and not branch.get("budget_group_id") and branch["budget"].get("max_total_tokens") is not None:
            self.runs.gateway.update_budget_group(spec["budget_group_id"], request["scope"], branch["budget"]["max_total_tokens"],
                "ttcs-budget-create-" + digest([owner, logical]))
        if self.on_run_prepared is not None:
            self.on_run_prepared(spec, "TTCS/" + branch["role"])

    def submit(self, task_id: str, *, goal: str, scope: Scope, workspace_root: str,
               branches: Sequence[BranchSpec], context: Sequence[ContentBlock] = (),
               parent: Mapping[str, str] | None = None,
               integrator: BranchSpec | None = None, working_directory: str = ".",
               context_files: Sequence[str] = (), materials: Sequence[dict] = (),
               scaling_directory: str | None = None, write_scope: Mapping | None = None,
               execution_target: Mapping | None = None) -> dict:
        if not task_id.strip() or not goal.strip() or not branches:
            raise ValueError("task_id, goal and at least one branch are required")
        if any(not branch.branch_id.strip() or branch.role not in ROLES for branch in branches):
            raise ValueError("each branch needs an identity and Generator/Verifier/Reviewer role")
        if len({branch.branch_id for branch in branches}) != len(branches):
            raise ValueError("branch_id must be unique within the task")
        if integrator and (integrator.role != "Integrator" or integrator.branch_id in {b.branch_id for b in branches}):
            raise ValueError("Integrator needs a distinct branch identity and Integrator role")
        for branch in [*branches, *([integrator] if integrator else [])]:
            names = {tool["name"] for tool in branch.tools}
            if any(not isinstance(name, str) or name not in names for name in branch.external_tools):
                raise ValueError("external_tools contains names only, each declared in tools")
        parent = metadata(dict(parent or {}))
        if parent and set(parent) - {"session_id", "loop_id", "step_id"}:
            raise ValueError("parent accepts only session_id/loop_id/step_id references")
        fields = input_fields(context, context_files, materials)
        request = {"goal": goal, "scope": scope, "workspace_root": workspace_root,
                   "branches": [configuration(branch) for branch in branches], "context": list(context),
                   "parent": dict(parent or {})}
        if integrator:
            request["integrator"] = configuration(integrator)
        if working_directory != ".":
            request["working_directory"] = working_directory
        request.update(fields)
        from .files import layout
        request.update(layout(scaling_directory, request["parent"], write_scope))
        if execution_target is not None:
            from aros_research.core.execution_target import validate as validate_target
            request["execution_target"] = validate_target(execution_target)
        validate(request)
        staged = bool(context or context_files or materials or any(
            branch.goal is not None or branch.depends_on for branch in [*branches, *([integrator] if integrator else [])]))
        owner = "ttcs:" + task_id
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            old = db.execute("SELECT request FROM ttcs_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
            if old and encode(metadata(json.loads(old["request"]))) != encode(request):
                saved = json.loads(old["request"])
                original = request
                if "cycle_id" in saved.get("parent", {}) and "loop_id" in request["parent"]:
                    original = {**request, "parent": dict(request["parent"])}
                    original["parent"]["cycle_id"] = original["parent"].pop("loop_id")
                if saved.get("submission_hash") != digest(original):
                    raise Conflict("task_id already identifies a different task")
            if old is None:
                db.execute("INSERT INTO ttcs_tasks(task_id,request) VALUES(:task_id,:request)",
                           dict(task_id=task_id, request=encode(request)))
                if integrator:
                    db.execute("INSERT INTO ttcs_integrations(task_id,config) VALUES(:task_id,:config)",
                               dict(task_id=task_id, config=encode(configuration(integrator))))
                if staged:
                    MaterialWorkflow.initialize(db, task_id, request)
                sequence = db.execute("SELECT rowid FROM ttcs_tasks WHERE task_id=:task", {"task": task_id}).fetchone()[0]
                for branch in (() if staged else branches):
                    run_id = "ttcs-" + uuid4().hex
                    system = role_prompt(branch.role)
                    spec = {"run_id": run_id, "scope": scope,
                            "domain": {"kind": "research_task", "id": f"{owner}:{branch.branch_id}", **dict(parent or {})},
                            "workspace_root": workspace_root, "model": branch.model,
                            "working_directory": working_directory,
                            "fallback_models": list(branch.fallback_models),
                            "tools": list(branch.tools), "budget": branch.budget,
                            "finalization": closing_policy(branch.model),
                            "messages": [
                                {"message_id": run_id + ":role", "role": "system", "content": [{"type": "text", "text": system}]},
                                {"message_id": run_id + ":goal", "role": "user", "content": [{"type": "text", "text": goal}, *context]},
                            ]}
                    from .files import execution, working_context
                    spec.update(execution(request, sequence, configuration(branch)))
                    spec["messages"][0]["content"][0]["text"] += "\n\n" + working_context(request, spec["working_directory"])
                    if branch.external_tools:
                        spec["external_tools"] = list(branch.external_tools)
                    if branch.budget_group_id:
                        spec["budget_group_id"] = branch.budget_group_id
                    RunBindings.reserve(db, owner, branch.branch_id, spec)
        self.runs.flush(owner)
        return self.get(task_id)

    def get(self, task_id: str) -> dict:
        return self._view(task_id, summary=False)

    def submission_target(self, task_id, default):
        with transaction(self.path) as db:
            field = json_text(db.dialect, "request", "execution_target")
            row = db.execute(f"SELECT {field} AS target FROM ttcs_tasks WHERE task_id=:task",
                             {"task": task_id}).fetchone()
        return default if row is None else json.loads(row["target"]) if row["target"] is not None else None

    def status(self, task_id: str) -> dict:
        """Read saved state and attempt identities without native or material bodies.

        branches/integration/runs retain their original IDs and event-completeness
        fields. No sync, dispatch or collection occurs; get/collect keep content.
        """
        from .status import project_status
        return project_status(self._view(task_id, summary=True))

    def _view(self, task_id: str, *, summary: bool) -> dict:
        if self.material_work.exists(task_id):
            return self.material_work.get(task_id, summary=summary)
        with transaction(self.path) as db:
            if summary:
                from .status import request_identity
                request = request_identity(db, task_id)
            else:
                task = db.execute("SELECT request FROM ttcs_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
                if task is None:
                    raise KeyError(task_id)
                request = metadata(json.loads(task["request"]))
        roles = {branch["branch_id"]: branch["role"] for branch in request["branches"]}
        integration = None
        if request.get("integrator"):
            roles[request["integrator"]["branch_id"]] = "Integrator"
        if summary:
            from .status import run_states
            projections = [{**row, "role": roles[row["branch_id"]]} for row in run_states(self.path, task_id)]
        else:
            projections = [{"branch_id": row["branch_id"], "role": roles[row["branch_id"]], **project_run(row)}
                           for row in self.runs.rows("ttcs:" + task_id)]
        branches = [row for row in projections if row["role"] != "Integrator"]
        if request.get("integrator"):
            with transaction(self.path) as db:
                progress = db.execute("SELECT state,control FROM ttcs_integrations WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
            integration = next((row for row in projections if row["role"] == "Integrator"), None)
            if integration is None:
                integration = {"branch_id": request["integrator"]["branch_id"], "role": "Integrator",
                               "run_id": None, "status": "paused" if progress["control"] == "pause" else progress["state"],
                               "content": [], "assets": [], "tool_results": [], "usage": {}, "events_complete": True}
        outcomes = [*branches, *([integration] if integration else [])]
        statuses = [branch["status"] for branch in outcomes]
        terminal = all(status in TERMINAL for status in statuses)
        if all(status == "completed" for status in statuses):
            status = "completed"
        elif terminal:
            has_output = any(branch.get("_has_output") or branch.get("content") or branch.get("assets")
                             or branch.get("tool_results") for branch in outcomes)
            status = "partial" if has_output else "cancelled" if all(s == "cancelled" for s in statuses) else "failed"
        elif "cancelling" in statuses:
            status = "cancelling"
        elif any(s in {"running", "ready", "pending"} for s in statuses):
            status = "running"
        else:
            status = "paused" if all(s in TERMINAL | {"paused"} for s in statuses) else "waiting"
        return {"task_id": task_id, "goal": request["goal"], "scope": request["scope"],
                "parent": request["parent"], "status": status, "terminal": terminal,
                "branches": branches, "integration": integration,
                "runs": [{"branch_id": item["branch_id"], "logical_branch_id": item["branch_id"],
                          "role": item["role"], "stage": "integration" if item["role"] == "Integrator" else "answer",
                          **{key: item[key] for key in ("planned_run_id", "native_created") if key in item},
                          **{key: item[key] for key in ("run_id", "status", "revision", "event_cursor", "events_complete", "waiting_reason")}}
                         for item in projections],
                "usage": usage_sum([branch["usage"] for branch in outcomes if branch.get("run_id")])}

    def sync(self, task_id: str, *, prepare: bool = False) -> dict:
        task = self.status(task_id)
        self.runs.refresh("ttcs:" + task_id, on_snapshot=lambda branch_id, snapshot: self._observed(task, branch_id, snapshot),
                          observation_key="files,research" if self.on_run_observed is not None else "files")
        if self.material_work.exists(task_id):
            if prepare:
                self.material_work.prepare(task_id)
                self.material_work.advance(task_id)
        elif task["integration"] and not task["integration"].get("run_id"):
            self._integrate(task_id)
        return self.get(task_id)

    def _observed(self, task, branch_id, snapshot):
        # A worker can reserve new physical Runs after sync reads the task.
        # Their durable logical binding, unlike that Run list, is stable.
        with transaction(self.path) as db:
            directory = db.execute(f"SELECT {json_text(db.dialect, 'request', 'scaling_directory')} FROM ttcs_tasks WHERE task_id=:task",
                                   {"task": task["task_id"]}).fetchone()[0]
            unit = db.execute("SELECT branch_id FROM ttcs_work_units WHERE task_id=:task AND unit_id=:unit",
                              {"task": task["task_id"], "unit": branch_id}).fetchone()
        logical = unit["branch_id"] if unit else branch_id
        if directory:
            from .files import queue
            queue(self, task["task_id"], snapshot)
        if self.on_run_observed is None:
            return
        roles = {branch["branch_id"]: "TTCS/" + branch["role"] for branch in
                 [*task["branches"], *([task["integration"]] if task["integration"] else [])]}
        if logical not in roles:
            roles[logical] = "TTCS/" + self.material_work.load(task["task_id"], summary=True)["record"]["branches"][logical]["role"]
        self.on_run_observed(snapshot, roles[logical])

    def pending_file_exports(self):
        from .files import pending
        return pending(self)

    def export_file(self, command_id):
        """Retry one readable contribution separately from native result consumption."""
        from .files import advance
        advance(self, command_id)

    def list(self, *, scope=None, session_id=None, loop_id=_ALL_LOOPS, before=None, limit=50, parent_sessions=None):
        if not 1 <= limit <= 200:
            raise ValueError("limit must be between 1 and 200")
        with transaction(self.path) as db:
            clauses, values = [], {"limit": limit + 1}
            for key, value in (scope or {}).items():
                if key not in {"user_id", "workspace_id", "project_id"}:
                    raise ValueError("Unknown scope field")
                clauses.append(f"{json_text(db.dialect, 'request', 'scope', key)}=:scope_{key}")
                values["scope_" + key] = value
            if session_id:
                clauses.append(f"{json_text(db.dialect, 'request', 'parent', 'session_id')}=:session_id")
                values["session_id"] = session_id
            if loop_id is not _ALL_LOOPS:
                field = json_text(db.dialect, "request", "parent", "loop_id")
                clauses.append(f"{field} IS NULL" if loop_id is None else f"{field}=:loop_id")
                if loop_id is not None:
                    values["loop_id"] = loop_id
            if parent_sessions is not None:
                parent = json_text(db.dialect, "request", "parent", "session_id")
                selected = ("SELECT jsonb_array_elements_text(CAST(:parent_sessions AS jsonb))"
                            if db.dialect == "postgresql" else "SELECT value FROM json_each(:parent_sessions)")
                clauses.append(f"({parent} IS NULL OR {parent} IN ({selected}))")
                values["parent_sessions"] = encode(list(parent_sessions))
            if before is not None:
                clauses.append("rowid<:before")
                values["before"] = before
            rows = db.execute("SELECT rowid AS cursor,task_id FROM ttcs_tasks"
                + (" WHERE " + " AND ".join(clauses) if clauses else "")
                + " ORDER BY rowid DESC LIMIT :limit", values).fetchall()
            items = []
            for row in rows[:limit]:
                task = self.status(row["task_id"])
                items.append({key: task[key] for key in ("task_id", "goal", "scope", "parent", "status", "terminal")})
        return {"items": items, "next_before": rows[limit - 1]["cursor"] if len(rows) > limit else None}

    def _integrate(self, task_id):
        task = self.get(task_id)
        if not task["integration"] or task["integration"].get("run_id"):
            return
        if not all(b["status"] in TERMINAL and b["events_complete"] for b in task["branches"]):
            return
        owner = "ttcs:" + task_id
        selected = self.model_update(task_id, "TTCS/Integrator") if self.model_update else None
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            progress = db.execute("SELECT * FROM ttcs_integrations WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
            if progress["state"] != "pending" or progress["control"] != "resume":
                return
            if all(b["status"] == "cancelled" for b in task["branches"]):
                db.execute("UPDATE ttcs_integrations SET state='cancelled' WHERE task_id=:task_id", {"task_id": task_id})
                return
            saved = db.execute("SELECT rowid,request FROM ttcs_tasks WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
            request = metadata(json.loads(saved["request"]))
            branch = prepare_reader({**json.loads(progress["config"]), **(selected or {})})
            run_id = "ttcs-" + uuid4().hex
            directory_field = json_text(db.dialect, "control_data", "spec", "working_directory")
            directories = {row["run_id"]: row["directory"] for row in db.execute(
                f"SELECT run_id,{directory_field} AS directory FROM auxiliary_runs WHERE owner=:owner", {"owner": owner})
                if row["directory"] is not None}
            contributions = [evidence(task_id, item, index + 1, directories=directories) if has_run_reader(branch)
                             else legacy_evidence(item, index + 1) for index, item in enumerate(task["branches"])]
            spec = {"run_id": run_id, "scope": request["scope"],
                    "domain": {"kind": "research_task", "id": owner + ":" + branch["branch_id"], **request["parent"]},
                    "workspace_root": request["workspace_root"], "model": branch["model"],
                    "working_directory": request.get("working_directory", "."),
                    "fallback_models": branch["fallback_models"], "tools": branch["tools"],
                    "external_tools": branch["external_tools"], "budget": branch["budget"],
                    "finalization": closing_policy(branch["model"]),
                    "messages": [
                        {"message_id": run_id + ":role", "role": "system", "content": [{"type": "text", "text": role_prompt("Integrator")}]},
                        {"message_id": run_id + ":goal", "role": "user", "content": [{"type": "text", "text": request["goal"]}, *request["context"]]},
                        {"message_id": run_id + ":contributions", "role": "user", "content": [{"type": "text", "text": encode(contributions)}]},
                    ]}
            from .files import execution, working_context
            spec.update(execution(request, saved["rowid"], branch))
            spec["messages"][0]["content"][0]["text"] += "\n\n" + working_context(request, spec["working_directory"])
            if branch.get("budget_group_id"):
                spec["budget_group_id"] = branch["budget_group_id"]
            spec["messages"].extend(retained_inputs(db, task_id, request, branch["branch_id"]))
            from .materials import capacity, measure
            limits = capacity(branch)
            measured = measure({"model": spec["model"], "messages": spec["messages"], "tools": spec["tools"]})
            if ((limits["input_tokens"] is not None and measured["tokens"] > limits["input_tokens"])
                    or limits["input_tokens"] is None and measured["text_bytes"] > 1024 * 1024):
                existing = db.execute("SELECT branch_id FROM auxiliary_runs WHERE owner=:owner", {"owner": owner}).fetchall()
                MaterialWorkflow.initialize(db, task_id, request, existing)
                return
            RunBindings.reserve(db, owner, branch["branch_id"], spec)
            db.execute("UPDATE ttcs_integrations SET state='reserved' WHERE task_id=:task_id", {"task_id": task_id})
        self.runs.flush(owner)

    def input(self, task_id: str, message: Message, command_id: str, *, branch_id: str | None = None) -> dict:
        if self.material_work.exists(task_id):
            return self.material_work.input(task_id, message, command_id, branch_id=branch_id)
        self.get(task_id)
        owner = "ttcs:" + task_id
        input_id = encode([command_id, branch_id])
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            previous = db.execute("SELECT message,branch_id FROM ttcs_inputs WHERE task_id=:task_id AND command_id=:command_id",
                                  dict(task_id=task_id, command_id=input_id)).fetchone()
            if previous and (previous["message"] != encode(message) or previous["branch_id"] != branch_id):
                raise Conflict("command_id identifies another input")
            if previous is None:
                request = json.loads(db.execute("SELECT request FROM ttcs_tasks WHERE task_id=:task",
                                                {"task": task_id}).fetchone()[0])
                selected = input_recipients(request, branch_id)
                progress = db.execute("SELECT * FROM ttcs_integrations WHERE task_id=:task_id", {"task_id": task_id}).fetchone()
                pending = (progress and progress["state"] == "pending"
                           and json.loads(progress["config"])["branch_id"] in selected)
                recipients = []
                for row in db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner", {"owner": owner}):
                    if row["branch_id"] not in selected:
                        continue
                    snapshot = metadata(json.loads(row["snapshot"])) if row["snapshot"] else {}
                    accepted = db.execute("SELECT 1 FROM auxiliary_commands WHERE command_id=:command",
                        {"command": "aux-" + digest([owner, row["branch_id"], command_id])}).fetchone()
                    if accepted or snapshot.get("status") not in TERMINAL:
                        recipients.append(row["branch_id"])
                if not pending and not recipients:
                    raise Conflict("No unfinished contribution accepts input")
                db.execute("""INSERT INTO ttcs_inputs(task_id,command_id,message,branch_id)
                    VALUES(:task_id,:command_id,:message,:branch_id)""",
                    dict(task_id=task_id, command_id=input_id, message=encode(message), branch_id=branch_id))
                for recipient in recipients:
                    RunBindings.enqueue(db, owner, recipient, "input", message, command_id)
        self.runs.flush(owner)
        return self.get(task_id)

    def control(self, task_id: str, operation: Literal["pause", "resume", "cancel"], command_id: str,
                *, branch_id: str | None = None) -> dict:
        if operation not in {"pause", "resume", "cancel"}:
            raise ValueError("operation must be pause, resume or cancel")
        return self.material_work.control(task_id, operation, command_id, branch_id=branch_id)

    def tool_result(self, task_id: str, branch_id: str, result: ToolResult, command_id: str) -> dict:
        self.get(task_id)
        self.runs.command("ttcs:" + task_id, "tool_result", result, command_id, branch_id)
        return self.get(task_id)

    def source(self, task_id: str, source_id: str, **selection) -> dict:
        if not self.material_work.exists(task_id):
            raise KeyError(task_id)
        return self.material_work.source(task_id, source_id, **selection)

    def read_run(self, task_id: str, run_id: str, **selection) -> dict:
        from .results import read_run
        return read_run(self.path, task_id, run_id, **selection)

    def identity(self, task_id: str) -> dict:
        with transaction(self.path) as db:
            fields = ",".join(f"{json_text(db.dialect, 'request', key)} AS {key}" for key in ("scope", "parent"))
            row = db.execute(f"SELECT {fields} FROM ttcs_tasks WHERE task_id=:task", {"task": task_id}).fetchone()
        if row is None:
            raise KeyError(task_id)
        return {"scope": json.loads(row["scope"]), "parent": metadata(json.loads(row["parent"]))}

    def read_material(self, task_id: str, source_id: str, *, block=0, offset=0, limit=65536, original=False) -> dict:
        """Read frozen parsed text by character or original bytes as base64."""
        return self.source(task_id, source_id, block=block, offset=offset, limit=limit, original=original)

    def work_units(self, task_id: str, *, after=None, limit=50) -> dict:
        self.get(task_id)
        if type(limit) is not int or not 1 <= limit <= 200:
            raise ValueError("limit must be between 1 and 200")
        with transaction(self.path) as db:
            rows = db.execute("SELECT * FROM ttcs_work_units WHERE task_id=:task"
                + (" AND unit_id>:after" if after is not None else "") + " ORDER BY unit_id LIMIT :limit",
                {"task": task_id, "after": after, "limit": limit + 1}).fetchall()
        return {"items": [{**dict(row), **{key: json.loads(row[key]) for key in ("inputs", "dependencies", "measurement")}}
                          for row in rows[:limit]],
                "next_after": rows[limit - 1]["unit_id"] if len(rows) > limit else None}

    def collect(self, task_id: str, consumer_id: str, *, allow_partial: bool = False) -> dict:
        """Return a durable receipt; allow_partial permits still-running branches."""
        _, receipt = self.poll(task_id, consumer_id, allow_partial=allow_partial)
        if receipt is None:
            raise NotReady("subresearch branches or their durable observations are not complete")
        return receipt

    def poll(self, task_id: str, consumer_id: str, *, allow_partial: bool = False) -> tuple[dict, dict | None]:
        if not consumer_id.strip():
            raise ValueError("consumer_id must not be empty")
        result = self.sync(task_id)
        ready = collection_ready(result)
        if not allow_partial and not ready:
            return result, None
        result_hash, receipt_id = collection_key(result, consumer_id, complete=ready)
        receipt = {"receipt_id": receipt_id,
                   "consumer_id": consumer_id, "result": result}
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            values = dict(task_id=task_id, consumer_id=consumer_id, result_hash=result_hash, receipt=encode(receipt))
            db.execute("""INSERT INTO ttcs_collections(task_id,consumer_id,result_hash,receipt)
                VALUES(:task_id,:consumer_id,:result_hash,:receipt)
                ON CONFLICT(task_id,consumer_id,result_hash) DO NOTHING""", values)
            row = db.execute("""SELECT receipt FROM ttcs_collections
                WHERE task_id=:task_id AND consumer_id=:consumer_id AND result_hash=:result_hash""", values).fetchone()
        return result, json.loads(row["receipt"])

    def extend(self, task_id: str, *, branches: Sequence[BranchSpec], command_id: str, feedback: str = "",
               context: Sequence[ContentBlock] = (), context_files: Sequence[str] = (), materials: Sequence[dict] = ()) -> dict:
        """Add finite follow-up work, preserving every original contribution."""
        from .tasks import extend
        return extend(self, task_id, branches=branches, command_id=command_id, feedback=feedback,
                      context=context, context_files=context_files, materials=materials)

    def continue_task(self, task_id: str, *, command_id: str, text: str,
                      branches: Sequence[Mapping] | None = None, context: Sequence[ContentBlock] = (),
                      context_files: Sequence[str] = (), materials: Sequence[dict] = ()) -> dict:
        """Continue with retained role profiles and one immutable command intent."""
        from .tasks import continue_task
        return continue_task(self, task_id, command_id=command_id, text=text, branches=branches,
                             context=context, context_files=context_files, materials=materials)

    def read_amendment(self, task_id: str, command_id: str) -> dict:
        """Return the retained caller fields, not their resolved branch profiles."""
        from .tasks import read_amendment
        return read_amendment(self, task_id, command_id)

    def has_continuation(self, task_id: str, command_id: str) -> bool:
        """A saved request can be replayed after its parent stops accepting work."""
        with transaction(self.path) as db:
            row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
        return bool(row and command_id in json.loads(row["record"]).get("continuations", {}))

    def pending_ids(self) -> list[str]:
        """Only unfinished Runs, unconsumed event pages or undelivered commands."""
        with transaction(self.path) as db:
            return [row[0][len("ttcs:"):] for row in db.execute(f"""SELECT owner FROM auxiliary_runs
                WHERE owner LIKE 'ttcs:%' AND {pending_binding(db.dialect)}
                UNION SELECT owner FROM auxiliary_commands WHERE owner LIKE 'ttcs:%' AND delivered=0 AND operation!='trace_export'
                UNION SELECT 'ttcs:' || task_id FROM ttcs_integrations WHERE state='pending' AND control='resume'
                    AND NOT EXISTS(SELECT 1 FROM ttcs_material_plans p WHERE p.task_id=ttcs_integrations.task_id)
                UNION SELECT 'ttcs:' || task_id FROM ttcs_material_plans WHERE state IN ('preparing','ready') AND control='resume'
                ORDER BY owner""")]

    def recover(self) -> list[dict]:
        return [self.sync(task_id, prepare=True) for task_id in self.pending_ids()]
