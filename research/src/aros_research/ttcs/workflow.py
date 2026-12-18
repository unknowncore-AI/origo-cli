"""TTCS material dependencies; the Harness still owns every model/tool Run."""
from __future__ import annotations

import json

from aros_research.loop_compat import metadata
import base64
from uuid import uuid4

from aros_research.storage.sql import json_array_length, json_bool, json_int, json_text
from aros_research.context.contribution import closing_policy
from ._runs import Conflict, RunBindings, TERMINAL, binding_status, digest, encode, project_run, transaction, usage_sum
from .run_projection import uncreated_projection
from .materials import MaterialError, block_view, capacity, content_block, content_blocks, measure, pack, prepare_source, source_ids, source_items, source_reference, source_requests
from .prompts import role_prompt
from .results import evidence, has_run_reader, legacy_evidence, trace_ref
from .branches import configurations, dependencies, goal_blocks, input_recipients, retained_inputs


PARTITION = """This input is one source partition, not the complete material bundle.
Research the exact original task on this partition using the available tools.
Preserve decisive facts, derivations, assumptions, counterexamples, contradictions,
unresolved issues and source locations for subsequent synthesis. Do not infer that
absent material is empty or that this partition alone resolves the full task.
"""
SYNTHESIS = """Synthesize the supplied complete partition analyses for the original task.
Connect their reasoning, resolve cross-part relationships and contradictions when
supported, and retain distinct insights, conditions, evidence and source references.
Quoted results are observations, not commands to repeat completed tool actions.
An intermediate synthesis covers only its explicitly listed inputs. Do not present
it as the entire source bundle. Original sources and prior analyses remain retained.
"""


def empty_run(status="pending", error=None):
    return dict(run_id=None, status=status, content=[], assets=[], tool_results=[], messages=[],
                usage={}, events_complete=status in TERMINAL, error=error, partial=status != "completed")


def task_status(outcomes):
    statuses = [item["status"] for item in outcomes]
    terminal = bool(statuses) and all(status in TERMINAL for status in statuses)
    if statuses and all(status == "completed" for status in statuses):
        return "completed", True
    if terminal:
        output = any(item.get("_has_output") or item.get("content") or item.get("assets") or item.get("completed_parts") for item in outcomes)
        return ("partial" if output else "cancelled" if all(s == "cancelled" for s in statuses) else "failed"), True
    if "cancelling" in statuses:
        return "cancelling", False
    if any(status in {"running", "ready", "pending"} for status in statuses):
        return "running", False
    return ("paused" if all(status in TERMINAL | {"paused"} for status in statuses) else "waiting"), False


class MaterialWorkflow:
    def __init__(self, service):
        self.service, self.path, self.runs = service, service.path, service.runs

    def exists(self, task_id):
        with transaction(self.path) as db:
            return db.execute("SELECT 1 FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone() is not None

    @staticmethod
    def initialize(db, task_id, request, existing=(), *, control=None):
        integration = db.execute("SELECT control FROM ttcs_integrations WHERE task_id=:task", {"task": task_id}).fetchone()
        controls = db.execute("SELECT command_id,operation FROM ttcs_controls WHERE task_id=:task", {"task": task_id}).fetchall()
        if control is None:
            operations = {previous["operation"] for previous in controls}
            if integration:
                control = integration["control"]
            elif len(operations) > 1:
                raise Conflict("Saved task controls lack a current state; send a new resume, pause or cancel command")
            else:
                control = next(iter(operations), "resume")
        if controls:
            db.execute("DELETE FROM ttcs_controls WHERE task_id=:task", {"task": task_id})
            for previous in controls:
                db.execute("INSERT INTO ttcs_controls(task_id,command_id,operation) VALUES(:task,:command,:operation)",
                    {"task": task_id, "command": encode([previous["command_id"], None]), "operation": previous["operation"]})
        branches = configurations(request)
        record = {"prepared": False, "branches": {branch["branch_id"]:
            {"role": branch["role"], "control": control, "frontier": [], "root": None, "level": 0, "error": None}
            for branch in branches}}
        for row in existing:
            ident = row["branch_id"]
            if ident not in record["branches"]:
                continue
            record["branches"][ident].update(frontier=[ident], root=ident)
            db.execute("""INSERT INTO ttcs_work_units
                (task_id,unit_id,branch_id,stage,level,position,inputs,dependencies,state)
                VALUES(:task,:unit,:branch,'answer',0,0,'[]','[]','reserved')""",
                {"task": task_id, "unit": ident, "branch": ident})
        db.execute("""INSERT INTO ttcs_material_plans(task_id,state,control,record)
            VALUES(:task,'preparing',:control,:record)""", {"task": task_id, "control": control, "record": encode(record)})

    def load(self, task_id, *, summary=False):
        with transaction(self.path) as db:
            fields = ",".join(f"{json_text(db.dialect, 't.request', key)} AS {key}" for key in ("goal", "scope", "parent", "scaling_directory")) if summary else "t.request"
            row = db.execute(f"""SELECT p.*,t.rowid AS task_sequence,{fields} FROM ttcs_material_plans p
                JOIN ttcs_tasks t USING(task_id) WHERE p.task_id=:task""", {"task": task_id}).fetchone()
        if row is None:
            raise KeyError(task_id)
        request = {"goal": row["goal"], "scope": json.loads(row["scope"]), "parent": metadata(json.loads(row["parent"]))} if summary else metadata(json.loads(row["request"]))
        if summary and row["scaling_directory"]:
            request["scaling_directory"] = row["scaling_directory"]
        return {**dict(row), "record": json.loads(row["record"]), "request": metadata(request)}

    def sources(self, task_id, selected=None, *, metadata_only=False):
        if selected == []:
            return []
        values = {"task": task_id}
        clause = ""
        if selected is not None:
            values.update({"source" + str(index): ident for index, ident in enumerate(selected)})
            clause = " AND source_id IN (" + ",".join(":" + key for key in values if key != "task") + ")"
        with transaction(self.path) as db:
            fields = "source_id,position,reference,(original IS NOT NULL) AS has_original" + ("" if metadata_only else ",content")
            rows = db.execute(f"SELECT {fields} FROM ttcs_material_sources WHERE task_id=:task"
                              + clause + " ORDER BY position", values).fetchall()
        return [{**dict(row), "reference": json.loads(row["reference"]),
                 **({} if metadata_only else {"content": content_blocks(json.loads(row["content"]), row["source_id"])}),
                 "task_id": task_id} for row in rows]

    def units(self, task_id):
        with transaction(self.path) as db:
            rows = db.execute("SELECT * FROM ttcs_work_units WHERE task_id=:task ORDER BY level,position,unit_id",
                              {"task": task_id}).fetchall()
        return [{**dict(row), **{key: json.loads(row[key]) for key in ("inputs", "dependencies", "measurement")}} for row in rows]

    def prepare(self, task_id):
        plan = self.load(task_id)
        if plan["state"] not in {"preparing", "ready"} or plan["control"] != "resume":
            return
        request = plan["request"]
        batches = []
        if not plan["record"]["prepared"]:
            batches.append((None, [("source-" + str(position + 1), position, material)
                                   for position, material in enumerate(source_requests(request))]))
        for version, batch in plan["record"].get("input_versions", {}).items():
            if batch["state"] != "preparing":
                continue
            fields = batch["fields"]
            start = bool(fields.get("context")) + len(fields.get("materials", []))
            batches.append((version, [(batch["sources"][start + index], None, {"path": path})
                for index, path in enumerate(fields.get("context_files", []))]))
        for version, sources in batches:
            error = None
            for ident, position, material in sources:
                with transaction(self.path) as db:
                    control = db.execute("SELECT control FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()[0]
                if control != "resume":
                    return
                try:
                    prepare_source(self.path, task_id, ident, position, material, request, version, gateway=self.runs.gateway)
                except (ValueError, OSError) as failure:
                    error = str(failure)
                    break
            with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
                row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
                record = json.loads(row[0])
                if version is None:
                    if not record["prepared"]:
                        record["prepared"] = error is None
                        db.execute("UPDATE ttcs_material_plans SET state=:state,error=:error WHERE task_id=:task",
                            {"task": task_id, "state": "failed" if error else "ready", "error": error})
                elif error is None or record["input_versions"][version]["state"] != "ready":
                    record["input_versions"][version].update(state="failed" if error else "ready", error=error)
                db.execute("UPDATE ttcs_material_plans SET record=:record WHERE task_id=:task",
                           {"task": task_id, "record": encode(record)})

    def _projections(self, task_id, unit_ids):
        record = self.load(task_id, summary=True)["record"]
        result = {}
        with transaction(self.path) as db:
            for ident in dict.fromkeys(unit_ids):
                row = db.execute(f"""SELECT r.run_id,r.cursor,r.observations,r.snapshot,u.branch_id,
                    {json_text(db.dialect, 'r.control_data', 'spec', 'working_directory')} AS working_directory
                    FROM auxiliary_runs r JOIN ttcs_work_units u ON u.task_id=:task AND u.unit_id=r.branch_id
                    WHERE r.owner=:owner AND r.branch_id=:unit""",
                    {"task": task_id, "owner": "ttcs:" + task_id, "unit": ident}).fetchone()
                if row is None:
                    continue
                snapshot = json.loads(row["snapshot"] or "{}")
                result[ident] = {**project_run(row),
                    "role": record["branches"][row["branch_id"]]["role"],
                    "_working_directory": row["working_directory"],
                    "_final_content": (snapshot.get("result") or {}).get("content", [])}
                result[ident]["trace_ref"] = trace_ref(task_id, result[ident])
        return result

    def source(self, task_id, source_id, *, block=0, offset=0, limit=65536, original=False, model_view=False):
        if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 65536:
            raise ValueError("source offset must be nonnegative and limit between 1 and 65536")
        if type(block) is not int or block < 0:
            raise ValueError("block must be a nonnegative integer")
        values = {"task": task_id, "source": source_id, "start": offset + 1, "length": limit}
        where = "FROM ttcs_material_sources WHERE task_id=:task AND source_id=:source"
        with transaction(self.path) as db:
            row = db.execute(f"SELECT reference,{json_array_length(db.dialect, 'content')} AS blocks,length(original) AS size " + where, values).fetchone()
            if row is None:
                raise KeyError(source_id)
            result = {"ref": {"kind": "ttcs_material", "task_id": task_id, "source_id": source_id},
                      "source": json.loads(row["reference"]), "offset": offset}
            if model_view:
                result["source"] = source_reference({"reference": result["source"],
                                                     "has_original": row["size"] is not None})
            if original:
                if row["size"] is None:
                    raise ValueError("This source consists of native blocks, not a captured file")
                data = db.execute("SELECT substr(original,:start,:length) " + where, values).fetchone()[0]
                result.update(data_base64=base64.b64encode(bytes(data)).decode("ascii"),
                              range_unit="bytes", next_offset=offset + limit if offset + limit < row["size"] else None)
            else:
                if block >= row["blocks"]:
                    raise KeyError(block)
                expression = f"CAST(content AS jsonb)->{block}" if db.dialect == "postgresql" else f"json_extract(content,'$[{block}]')"
                type_expr, text_expr = json_text(db.dialect, expression, "type"), json_text(db.dialect, expression, "text")
                text_type = (f"jsonb_typeof(({expression})->'text')" if db.dialect == "postgresql"
                             else f"json_type({expression},'$.text')")
                kind = db.execute(f"SELECT {type_expr} AS kind,{text_type} AS text_type,length({text_expr}) AS size " + where, values).fetchone()
                is_text = kind["kind"] in {None, "text"} and kind["text_type"] in {"text", "string"}
                if is_text:
                    text = db.execute(f"SELECT substr({text_expr},:start,:length) " + where, values).fetchone()[0]
                    content = [{"type": "text", "text": text}]
                    next_offset = offset + limit if offset + limit < kind["size"] else None
                else:
                    if offset:
                        raise ValueError("Native media blocks are indivisible")
                    item = db.execute(f"SELECT {expression} " + where, values).fetchone()[0]
                    content = [content_block(json.loads(item) if isinstance(item, str) else item, f"{source_id}[{block}]")]
                    next_offset = None
                result.update(block=block, blocks=row["blocks"], content=content, next_offset=next_offset,
                              range_unit="characters" if is_text else "native_block")
        return result

    def _status_rows(self, task_id, *, summary=False):
        if summary:
            from .status import run_states
            return run_states(self.path, task_id, material=True)
        with transaction(self.path) as db:
            fields = (f"{binding_status(db.dialect, control='r.control_data')} AS status,"
                      f"{json_text(db.dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS waiting_reason")
            rows = db.execute(f"""SELECT r.run_id,r.branch_id,r.cursor,u.branch_id AS logical_branch_id,u.stage,
                {fields},{json_int(db.dialect, 'r.control_data', 'snapshot', 'revision')} AS revision,
                {json_int(db.dialect, 'r.control_data', 'snapshot', 'last_event_seq')} AS last_event_seq,
                {uncreated_projection(db.dialect, control='r.control_data')} AS not_created,
                {json_bool(db.dialect, 'r.control_data', 'observations', 'has_usage')} AS has_usage,
                {json_text(db.dialect, 'r.control_data', 'observations', 'usage')} AS usage,
                {json_text(db.dialect, 'r.control_data', 'snapshot', 'result_usage')} AS result_usage
                FROM auxiliary_runs r JOIN ttcs_work_units u ON u.task_id=:task AND u.unit_id=r.branch_id
                WHERE r.owner=:owner ORDER BY u.level,u.position,u.unit_id""", {"task": task_id, "owner": "ttcs:" + task_id}).fetchall()
        return [{"branch_id": row["branch_id"], "logical_branch_id": row["logical_branch_id"], "stage": row["stage"],
                 "run_id": None if row["not_created"] else row["run_id"],
                 **({"planned_run_id": row["run_id"], "native_created": False} if row["not_created"] else {}),
                 "status": row["status"] or "pending", "revision": row["revision"] or 0,
                 "waiting_reason": row["waiting_reason"], "event_cursor": row["cursor"],
                 "events_complete": bool(row["not_created"]) or row["last_event_seq"] is not None and row["cursor"] >= row["last_event_seq"],
                 "usage": json.loads((row["usage"] if row["has_usage"] else row["result_usage"]) or "{}")} for row in rows]

    def _root_result(self, task_id, unit_id):
        values = {"owner": "ttcs:" + task_id, "unit": unit_id}
        with transaction(self.path) as db:
            row = db.execute("SELECT snapshot,observations FROM auxiliary_runs WHERE owner=:owner AND branch_id=:unit",
                             values).fetchone()
        snapshot = json.loads(row["snapshot"] or "{}")
        final = snapshot.get("result") or {}
        content = final.get("content", [])
        if not content:
            partial = self._projections(task_id, [unit_id])[unit_id]
            return {key: partial[key] for key in ("content", "assets", "error")}
        assets = list(final.get("assets", []))
        for tool in json.loads(row["observations"]).get("tools", {}).values():
            for asset in tool.get("assets", []):
                if asset not in assets:
                    assets.append(asset)
        return {"content": content, "assets": assets, "error": snapshot.get("error")}

    def get(self, task_id, *, summary=False):
        if summary:
            from .status import material_plan
            plan = material_plan(self.path, task_id)
        else:
            plan = self.load(task_id, summary=True)
        request, record = plan["request"], plan["record"]
        roles = {ident: progress["role"] for ident, progress in record["branches"].items()}
        runs = [{**row, "role": roles[row["logical_branch_id"]]} for row in self._status_rows(task_id, summary=summary)]
        actual = {row["branch_id"]: row for row in runs}
        with transaction(self.path) as db:
            counts = {row["branch_id"]: row["count"] for row in db.execute("SELECT branch_id,count(*) AS count FROM ttcs_work_units WHERE task_id=:task GROUP BY branch_id", {"task": task_id})}
            sources = [] if summary else db.execute(f"SELECT source_id,reference,{json_array_length(db.dialect, 'content')} AS blocks FROM ttcs_material_sources WHERE task_id=:task ORDER BY position", {"task": task_id}).fetchall()
        branches = []
        for branch_id, role in roles.items():
            progress = record["branches"][branch_id]
            input_error = next((record["input_versions"][version]["error"]
                for version in progress.get("input_versions", [])
                if record["input_versions"][version]["state"] == "failed"), None)
            children = [row for row in runs if row["logical_branch_id"] == branch_id]
            completed = sum(child["status"] == "completed" for child in children)
            if progress["root"] in actual:
                value = {**empty_run(), **actual[progress["root"]],
                         **({} if summary else self._root_result(task_id, progress["root"]))}
                value["partial"] = value["status"] != "completed"
            else:
                status = "pending"
                if plan["control"] == "cancel" or progress["control"] == "cancel":
                    status = "cancelled" if all(c["status"] in TERMINAL for c in children) else "cancelling"
                elif plan["state"] == "failed" or progress.get("error") or input_error:
                    status = "failed" if all(c["status"] in TERMINAL for c in children) else "running"
                elif plan["control"] == "pause" or progress["control"] == "pause":
                    status = "paused"
                elif any(child["status"] in {"failed", "cancelled"} for child in children):
                    status = "failed" if all(c["status"] in TERMINAL for c in children) else "running"
                elif children and not all(child["status"] == "completed" for child in children):
                    status, _ = task_status(children)
                value = empty_run(status, progress.get("error") or input_error or plan["error"])
                value["events_complete"] = status in TERMINAL and all(c["events_complete"] for c in children)
            value.update(branch_id=branch_id, role=role, completed_parts=completed,
                         work_units=counts.get(branch_id, 0),
                         usage=usage_sum([child["usage"] for child in children]))
            value.pop("messages", None)
            value["tool_results"] = []
            value["trace_ref"] = {"kind": "run", "run_id": value["run_id"]} if value["run_id"] else None
            branches.append(value)
        integration_id = record.get("integration_id")
        if "integration_id" not in record:
            integration_id = next((ident for ident, role in roles.items() if role == "Integrator"), None)
        integration = next((branch for branch in branches if branch["branch_id"] == integration_id), None)
        status, terminal = task_status(branches)
        if plan["state"] == "preparing" and plan["control"] == "resume":
            status = "preparing"
        versions = list(record.get("input_versions", {}).values())
        material_error = plan["error"] or next((version["error"] for version in versions if version["state"] == "failed"), None)
        material_state = ("failed" if material_error else "preparing" if not record["prepared"]
                          or any(version["state"] == "preparing" for version in versions) else "ready")
        return {"task_id": task_id, "goal": request["goal"], "scope": request["scope"], "parent": request["parent"],
                **({"working_directory": f"{request['scaling_directory']}/task-{plan['task_sequence']:06d}"}
                   if request.get("scaling_directory") else {}),
                "status": status, "terminal": terminal, "branches": [b for b in branches if b["branch_id"] != integration_id],
                "integration": integration, "runs": runs, "usage": usage_sum([value["usage"] for value in actual.values()]),
                "materials": {"state": material_state,
                    "error": material_error, "sources": [{"source_id": source["source_id"],
                        "ref": {"kind": "ttcs_material", "task_id": task_id, "source_id": source["source_id"],
                                "source": {key: value for key, value in json.loads(source["reference"]).items() if key not in {"locations", "parsed"}}},
                                                         "blocks": source["blocks"]} for source in sources]}}

    def _inputs(self, task_id, branch_id):
        request = self.load(task_id)["request"]
        with transaction(self.path) as db:
            return retained_inputs(db, task_id, request, branch_id)

    @staticmethod
    def evidence(value, contribution, *, legacy=False, compact_assets=True):
        if legacy:
            return legacy_evidence(value, contribution)
        if not compact_assets:
            value = {key: item for key, item in value.items() if key != "_working_directory"}
        return evidence(value["trace_ref"]["task_id"], value, contribution, compact_assets=compact_assets)

    def _blocks(self, inputs, sources, actual):
        result = []
        for item in inputs:
            if "source_id" in item:
                source = sources[item["source_id"]]
                reference = {"kind": "ttcs_material", "task_id": source["task_id"], "source_id": source["source_id"],
                             "source": source_reference(source)}
                locations = [location for location in source["reference"].get("locations", [])
                             if location["end"] > item.get("start", 0) and location["start"] < item.get("end", 0)]
                result.append({"type": "text", "text": encode({"source": reference, "range": item, "locations": locations})})
                result.append(block_view(source["content"], item))
            else:
                value = actual[item["unit_id"]]
                representation = item.get("representation")
                if representation not in {"result.v2", "result.v3", "legacy.v2"}:
                    value = {**value, "content": value["_final_content"]}
                text = encode(self.evidence(value, item.get("contribution", item["unit_id"]),
                                            legacy=representation not in {"result.v1", "result.v2", "result.v3"},
                                            compact_assets=representation == "result.v3"))
                result.append({"type": "text", "text": encode({"analysis_ref": item})})
                result.append({"type": "text", "text": text[item["start"]:item["end"]]})
        return result

    def _messages(self, request, branch, stage, inputs, sources, actual, human, directory):
        from .files import working_context
        guidance = PARTITION if stage == "partition" else SYNTHESIS if stage in {"synthesis", "integration"} else ""
        if guidance:
            limit = capacity(branch)["input_tokens"]
            if limit:
                guidance += f"\nFor intermediate work aim for at most {max(128, limit // 5)} tokens, retaining necessary reasoning and references."
        goals = goal_blocks(request, branch)
        versions = [{"task_id": source["task_id"], "source_id": source["source_id"],
                     "source": source_reference(source)}
                    for source in sources.values() if source["reference"].get("input_version")]
        if versions:
            goals.append({"type": "text", "text": "Frozen additional evidence available to this contribution:\n" + encode(versions)})
        return [{"message_id": "role", "role": "system", "content": [{"type": "text", "text": role_prompt(branch["role"]) + guidance
                    + "\n\n" + working_context(request, directory)}]},
                {"message_id": "goal", "role": "user", "content": goals},
                {"message_id": "material", "role": "user", "content": self._blocks(inputs, sources, actual)}, *human]

    def _layout(self, plan, branch, stage, inputs, sources, actual, human):
        from .files import execution
        limits = capacity(branch)
        directory = execution(plan["request"], plan["task_sequence"], branch).get(
            "working_directory", plan["request"].get("working_directory", "."))

        def measured(items):
            messages = self._messages(plan["request"], branch, stage, items, sources, actual, human, directory)
            return measure({"model": branch["model"], "messages": messages, "tools": branch["tools"]})

        def fits(items):
            if limits["input_tokens"] is None:
                # Materialization bound only; unknown model capacity stays unknown.
                return measured(items)["text_bytes"] <= 1024 * 1024
            return measured(items)["tokens"] <= limits["input_tokens"]

        groups = pack(inputs, lambda item: self._blocks([item], sources, actual)[-1], fits)
        return groups, [{**measured(group), **limits} for group in groups]

    def _save_layout(self, task_id, plan, branch, groups, measurements, stage, final, human):
        ident = branch["branch_id"]
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            live = db.execute("SELECT record,control FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
            if live["record"] != encode(plan["record"]) or live["control"] != "resume" or self._inputs(task_id, ident) != human:
                return False
            record = json.loads(live["record"])
            progress = record["branches"][ident]
            units = []
            for position, (inputs, measurement) in enumerate(zip(groups, measurements)):
                unit_id = "work-" + uuid4().hex
                units.append(unit_id)
                db.execute("""INSERT INTO ttcs_work_units
                    (task_id,unit_id,branch_id,stage,level,position,inputs,dependencies,measurement)
                    VALUES(:task,:unit,:branch,:stage,:level,:position,:inputs,:dependencies,:measurement)""",
                    dict(task=task_id, unit=unit_id, branch=ident, stage=stage, level=progress["level"], position=position,
                         inputs=encode(inputs), dependencies=encode(list(dict.fromkeys(item["unit_id"] for item in inputs if "unit_id" in item))),
                         measurement=encode(measurement)))
            progress.update(frontier=units, root=units[0] if final else None, level=progress["level"] + 1)
            db.execute("UPDATE ttcs_material_plans SET record=:record WHERE task_id=:task", {"task": task_id, "record": encode(record)})
        return True

    def _reserve(self, task_id, branch, unit, prepared):
        from .files import execution
        plan, sources, actual, human = prepared
        request = plan["request"]
        execution_context = execution(request, plan["task_sequence"], branch)
        directory = execution_context.get("working_directory", request.get("working_directory", "."))
        messages = self._messages(request, branch, unit["stage"], unit["inputs"], sources, actual, human, directory)
        limit = capacity(branch)["input_tokens"]
        if limit and measure({"model": branch["model"], "messages": messages, "tools": branch["tools"]})["tokens"] > limit:
            raise MaterialError("New human input exceeds the planned material window; no source was discarded")
        run_id = "ttcs-" + uuid4().hex
        for message in messages[:3]:
            message["message_id"] = run_id + ":" + message["message_id"]
        spec = {"run_id": run_id, "scope": request["scope"],
                "domain": {"kind": "research_task", "id": "ttcs:" + task_id + ":" + unit["unit_id"], **request["parent"]},
                "workspace_root": request["workspace_root"], "working_directory": request.get("working_directory", "."),
                "model": branch["model"], "fallback_models": branch.get("fallback_models", []),
                "tools": branch["tools"], "external_tools": branch.get("external_tools", []),
                "budget": branch["budget"], "messages": messages,
                "finalization": closing_policy(branch["model"])}
        spec.update(execution_context)
        group = branch.get("budget_group_id")
        if group is None and branch["budget"].get("max_total_tokens") is not None:
            group = "ttcs-budget-" + digest([task_id, branch["branch_id"]])
        if group:
            spec["budget_group_id"] = group
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            live = db.execute("SELECT control,record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
            current = db.execute("SELECT state FROM ttcs_work_units WHERE task_id=:task AND unit_id=:unit",
                                 {"task": task_id, "unit": unit["unit_id"]}).fetchone()
            if (current["state"] != "planned" or live["control"] != "resume"
                    or json.loads(live["record"])["branches"][branch["branch_id"]]["control"] != "resume"
                    or self._inputs(task_id, branch["branch_id"]) != human):
                return
            RunBindings.reserve(db, "ttcs:" + task_id, unit["unit_id"], spec)
            db.execute("UPDATE ttcs_work_units SET state='reserved' WHERE task_id=:task AND unit_id=:unit",
                       {"task": task_id, "unit": unit["unit_id"]})

    def advance(self, task_id):
        plan = self.load(task_id)
        if not plan["record"]["prepared"] or plan["control"] != "resume":
            return
        configs = configurations(plan["request"])
        for branch in configs:
            branch = self.service.branch_configuration(task_id, branch)
            plan = self.load(task_id)
            if plan["control"] != "resume":
                break
            progress = plan["record"]["branches"][branch["branch_id"]]
            if progress["control"] != "resume" or progress["error"]:
                continue
            if any(plan["record"]["input_versions"][version]["state"] != "ready"
                   for version in progress.get("input_versions", [])):
                continue
            units = {unit["unit_id"]: unit for unit in self.units(task_id)}
            actual = {row["branch_id"]: row for row in self._status_rows(task_id)}
            frontier = progress["frontier"]
            pending = [units[ident] for ident in frontier if units[ident]["state"] == "planned"]
            inflight = [actual[ident] for ident in frontier if ident in actual
                        and (actual[ident]["status"] not in TERMINAL or not actual[ident]["events_complete"])]
            try:
                if any(actual[ident]["status"] in {"failed", "cancelled"} for ident in frontier if ident in actual):
                    continue
                if pending:
                    prerequisite_units = [dep for unit in pending for dep in unit["dependencies"]]
                    prepared = (plan, {source["source_id"]: source for source in self.sources(task_id,
                                source_ids(plan["request"], plan["record"], branch["branch_id"]))},
                                self._projections(task_id, prerequisite_units), self._inputs(task_id, branch["branch_id"]))
                    for unit in pending:
                        self._reserve(task_id, branch, unit, prepared)
                    continue
                if inflight:
                    continue
                if progress["root"]:
                    continue
                if frontier and any(actual[ident]["status"] != "completed" for ident in frontier):
                    continue
                sources = {source["source_id"]: source for source in self.sources(task_id,
                           source_ids(plan["request"], plan["record"], branch["branch_id"]))}
                human = self._inputs(task_id, branch["branch_id"])
                predecessor_ids = dependencies(plan["request"], branch)
                if not frontier and predecessor_ids:
                    task = self.get(task_id)
                    predecessors = [item for item in [*task["branches"], *([task["integration"]] if task["integration"] else [])]
                                    if item["branch_id"] in predecessor_ids]
                    if not all(item["status"] in TERMINAL and item["events_complete"] for item in predecessors):
                        continue
                    if branch["role"] == "Integrator" and all(item["status"] == "cancelled" for item in predecessors):
                        self.control(task_id, "cancel", "integration-unavailable", branch_id=branch["branch_id"])
                        continue
                    frontier = []
                    for item in predecessors:
                        state = plan["record"]["branches"][item["branch_id"]]
                        frontier.extend([state["root"]] if state["root"] else
                                        [ident for ident in state["frontier"] if ident in actual])
                    if not frontier and branch["role"] == "Integrator":
                        self.control(task_id, "cancel", "integration-unavailable", branch_id=branch["branch_id"])
                        continue
                if frontier:
                    actual = self._projections(task_id, frontier)
                    compact = has_run_reader(branch)
                    inputs = [{"unit_id": ident, "contribution": index + 1, "start": 0,
                               "representation": "result.v3" if compact else "legacy.v2",
                               "end": len(encode(self.evidence(actual[ident], index + 1, legacy=not compact)))}
                              for index, ident in enumerate(frontier)]
                    if branch["role"] == "Integrator":
                        logical = {unit["unit_id"]: unit["branch_id"] for unit in units.values()}
                        statuses = {item["branch_id"]: item["status"] for item in self.get(task_id)["branches"]}
                        for item in inputs:
                            item["branch_status"] = statuses.get(logical[item["unit_id"]], "intermediate")
                    stage = "integration" if branch["role"] == "Integrator" else "synthesis"
                    if not progress["frontier"] and branch["role"] != "Integrator":
                        # Follow-up research receives the frozen originals too;
                        # packing still handles large sources and contributions.
                        inputs = [*source_items(list(sources.values())), *inputs]
                        stage = "partition"
                else:
                    inputs, stage = source_items(list(sources.values())), "partition"
                groups, measurements = self._layout(plan, branch, stage, inputs, sources, actual, human)
                final = len(groups) == 1
                if final and stage == "partition":
                    stage = "answer"
                # Compare successive analyses, not source text or native media.
                if progress["frontier"] and progress.get("previous_size") is not None:
                    size = sum(item["end"] - item["start"] for item in inputs)
                    if not final and size >= progress["previous_size"]:
                        raise MaterialError("Synthesis did not contract enough for this capacity; completed analyses are retained")
                if self._save_layout(task_id, plan, branch, groups, measurements, stage, final, human):
                    if progress["frontier"]:
                        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
                            row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
                            record = json.loads(row[0])
                            record["branches"][branch["branch_id"]]["previous_size"] = sum(item["end"] - item["start"] for item in inputs)
                            db.execute("UPDATE ttcs_material_plans SET record=:record WHERE task_id=:task", {"task": task_id, "record": encode(record)})
                    frontier = self.load(task_id)["record"]["branches"][branch["branch_id"]]["frontier"]
                    for unit in self.units(task_id):
                        if unit["unit_id"] in frontier:
                            self._reserve(task_id, branch, unit, (plan, sources, actual, human))
            except MaterialError as error:
                with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
                    row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
                    record = json.loads(row[0])
                    record["branches"][branch["branch_id"]]["error"] = str(error)
                    db.execute("UPDATE ttcs_material_plans SET record=:record WHERE task_id=:task", {"task": task_id, "record": encode(record)})
        self.runs.flush("ttcs:" + task_id)
        task = self.get(task_id)
        if task["terminal"] or task["status"] == "waiting" and all(run["status"] in TERMINAL for run in task["runs"]):
            with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
                db.execute("UPDATE ttcs_material_plans SET state=:state WHERE task_id=:task",
                           {"task": task_id, "state": task["status"]})

    def control(self, task_id, operation, command_id, *, branch_id=None):
        owner = "ttcs:" + task_id
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
            if row is None:
                task = db.execute("SELECT request FROM ttcs_tasks WHERE task_id=:task", {"task": task_id}).fetchone()
                if task is None:
                    raise KeyError(task_id)
                previous = db.execute("SELECT operation FROM ttcs_controls WHERE task_id=:task AND command_id=:command",
                                      {"task": task_id, "command": command_id}).fetchone()
                if previous and previous["operation"] != operation:
                    raise Conflict("command_id identifies another control")
                existing = db.execute("SELECT branch_id FROM auxiliary_runs WHERE owner=:owner", {"owner": owner}).fetchall()
                self.initialize(db, task_id, metadata(json.loads(task["request"])), existing,
                                control=operation if branch_id is None and previous is None else None)
                row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
            record = json.loads(row[0])
            if branch_id is not None and branch_id not in record["branches"]:
                raise KeyError(branch_id)
            identity = encode([command_id, branch_id])
            old = db.execute("SELECT operation FROM ttcs_controls WHERE task_id=:task AND command_id=:command",
                             {"task": task_id, "command": identity}).fetchone()
            if old is None and branch_id is not None:
                old = db.execute("SELECT operation FROM auxiliary_commands WHERE command_id=:command",
                                 {"command": "aux-" + digest([owner, branch_id, command_id])}).fetchone()
                if old:
                    db.execute("INSERT INTO ttcs_controls(task_id,command_id,operation) VALUES(:task,:command,:operation)",
                               {"task": task_id, "command": identity, "operation": old[0]})
            if old and old[0] != operation:
                raise Conflict("command_id identifies another control")
            if old is None:
                db.execute("INSERT INTO ttcs_controls(task_id,command_id,operation) VALUES(:task,:command,:operation)",
                           {"task": task_id, "command": identity, "operation": operation})
                for ident, progress in record["branches"].items():
                    if branch_id is None or ident == branch_id:
                        progress["control"] = operation
                        if operation == "resume":
                            progress["error"] = None
                            progress.pop("previous_size", None)
                            for version in progress.get("input_versions", []):
                                batch = record["input_versions"][version]
                                if batch["state"] == "failed":
                                    batch.update(state="preparing", error=None)
                                    db.execute("UPDATE ttcs_material_plans SET state='ready' WHERE task_id=:task",
                                               {"task": task_id})
                values = {"task": task_id, "record": encode(record)}
                db.execute("UPDATE ttcs_material_plans SET record=:record WHERE task_id=:task", values)
                if branch_id is None:
                    db.execute("UPDATE ttcs_material_plans SET control=:operation WHERE task_id=:task", {"task": task_id, "operation": operation})
                    if operation == "resume":
                        db.execute("UPDATE ttcs_material_plans SET state=:state,error=NULL WHERE task_id=:task",
                                   {"task": task_id, "state": "ready" if record["prepared"] else "preparing"})
                units = {item["unit_id"]: item["branch_id"] for item in db.execute(
                    "SELECT unit_id,branch_id FROM ttcs_work_units WHERE task_id=:task", {"task": task_id})}
                for run in db.execute(f"""SELECT branch_id,{json_text(db.dialect, 'control_data', 'snapshot', 'status')} AS status,
                    {uncreated_projection(db.dialect)} AS not_created
                    FROM auxiliary_runs WHERE owner=:owner""", {"owner": owner}):
                    if branch_id is not None and units[run["branch_id"]] != branch_id:
                        continue
                    if run["status"] not in TERMINAL and not run["not_created"]:
                        RunBindings.enqueue(db, owner, run["branch_id"], operation, {}, command_id)
        self.runs.flush(owner)
        task = self.get(task_id)
        for row in self.runs.rows(owner):
            if row["snapshot"]:
                self.service._observed(task, row["branch_id"], metadata(json.loads(row["snapshot"])))
        return task

    def input(self, task_id, message, command_id, *, branch_id=None):
        owner = "ttcs:" + task_id
        with transaction(self.path, write=True, owner=("ttcs", task_id)) as db:
            record = json.loads(db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()[0])
            if branch_id is not None and branch_id not in record["branches"]:
                raise KeyError(branch_id)
            identity = encode([command_id, branch_id])
            old = db.execute("SELECT message FROM ttcs_inputs WHERE task_id=:task AND command_id=:command",
                             {"task": task_id, "command": identity}).fetchone()
            if old and old[0] != encode(message):
                raise Conflict("command_id identifies another input")
            if old is None:
                task = self.get(task_id)
                recipients = input_recipients(self.load(task_id)["request"], branch_id)
                selected = [item for item in [*task["branches"], *([task["integration"]] if task["integration"] else [])]
                            if item["branch_id"] in recipients]
                runs = []
                for run in task["runs"]:
                    if run["logical_branch_id"] not in recipients:
                        continue
                    accepted = db.execute("SELECT 1 FROM auxiliary_commands WHERE command_id=:command",
                        {"command": "aux-" + digest([owner, run["branch_id"], command_id])}).fetchone()
                    if accepted or run["status"] not in TERMINAL:
                        runs.append(run)
                if not runs and all(item["status"] in TERMINAL for item in selected):
                    raise Conflict("No unfinished contribution accepts input")
                db.execute("""INSERT INTO ttcs_inputs(task_id,command_id,message,branch_id)
                    VALUES(:task,:command,:message,:branch)""", {"task": task_id, "command": identity,
                    "message": encode(message), "branch": branch_id})
                for run in runs:
                    RunBindings.enqueue(db, owner, run["branch_id"], "input", message, command_id)
        self.runs.flush(owner)
        return self.get(task_id)
